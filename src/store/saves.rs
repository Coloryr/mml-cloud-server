//! 存档：分批上传、清单、整包拉取与历史备份

use super::*;

pub(super) fn handle(store: &mut Store, call: &Call<'_>) -> Result<Option<Reply>> {
    let action = call.action;
    let headers = call.headers;
    let body = call.body;
    let account = call.account;
    let quota = call.quota;
    let instance = call.instance;
    // 存档：云端只保留当前最新一份 files/，覆盖前把旧版本打成 zip 放 backup/saves/<uuid>/
    if action == "putbase" || action == "putdelta" {
        let save_uuid =
            Uuid::parse_str(&text(headers, "save")?).map_err(|_| Error::new("err.cloudPath"))?;
        let dir = instance.join("saves").join(save_uuid.to_string());
        let files = dir.join("files");
        let stage = store.staging()?;
        let staged = stage.0.join("files");
        fs::create_dir_all(&staged)?;
        if files.is_dir() {
            archive::copy_tree(&files, &staged)?;
        }
        if action == "putbase" {
            // 完整包：从空目录开始，等于整份替换
            let _ = fs::remove_dir_all(&staged);
            fs::create_dir_all(&staged)?;
        }
        let upload = body.path(&stage.0.join("body.zip"))?;
        archive::apply_file(&staged, &upload, &stage.0.join("apply-backup"))?;

        let mut info: SaveInfo = load(&dir.join("save.json"))?;
        if action == "putbase" {
            info.name = text(headers, "name")?;
            info.revision = 0;
        }
        info.revision += 1;
        info.time = Utc::now().to_rfc3339();
        // 这份清单同时喂给缓存与配额检查，省掉一次全盘重算
        let manifest = archive::scan(&staged)?;
        info.size = archive::disk_usage(&staged)?;

        // 覆盖前留一份压缩包：其它版本都在这里
        if files.is_dir() {
            let manifest = archive::scan(&files)?;
            if !manifest.is_empty() {
                let backup = instance
                    .join("backup")
                    .join("saves")
                    .join(save_uuid.to_string());
                fs::create_dir_all(&backup)?;
                // 历史备份直接流式写盘：几个 GB 的存档不能整份进内存
                let name = format!("{}.zip", Utc::now().timestamp_millis());
                archive::zip_manifest_to(&files, &manifest, &backup.join(name))?;
            }
        }

        store.check_quota(
            &account,
            quota,
            archive::disk_usage(&dir)?,
            archive::disk_usage(&stage.0)?,
        )?;
        fs::create_dir_all(&dir)?;
        store.replace(&stage, &staged, &files)?;
        save(&dir.join("save.json"), &info)?;
        // 新的文件清单直接进缓存，之后列表与清单查询不用再扫盘
        let revision = info.revision;
        store.cache_save(
            &instance,
            &save_uuid.to_string(),
            SaveMeta {
                files: manifest,
                icon: icon(&files).unwrap_or_default(),
                info,
            },
        );
        return done(Reply::Json(json!({"res":100,"revision":revision})));
    }
    if action == "getsaves" {
        let mut list = Vec::new();
        for (uuid, meta) in store.saves_of(&instance)?.iter() {
            list.push(json!({
                "UUID": uuid,
                "Name": meta.info.name,
                "Revision": meta.info.revision,
                "Time": meta.info.time,
                "Size": meta.info.size,
            }));
        }
        return done(Reply::Json(json!({"res":100,"list":list})));
    }
    if action == "getsavefiles" {
        let save_uuid = text(headers, "save")?;
        let index = store.saves_of(&instance)?;
        let Some(meta) = index.get(&save_uuid) else {
            return Err(Error::new("err.cloudMissing"));
        };
        return done(Reply::Json(json!({"res":100,"list":meta.files})));
    }
    if action == "pullbase" {
        let save_uuid =
            Uuid::parse_str(&text(headers, "save")?).map_err(|_| Error::new("err.cloudPath"))?;
        let files = instance
            .join("saves")
            .join(save_uuid.to_string())
            .join("files");
        let index = store.saves_of(&instance)?;
        let Some(meta) = index.get(&save_uuid.to_string()) else {
            return Err(Error::new("err.cloudMissing"));
        };
        if !files.is_dir() {
            return Err(Error::new("err.cloudMissing"));
        }
        let manifest = meta.files.clone();
        if manifest.is_empty() {
            return Err(Error::new("err.cloudMissing"));
        }
        return done(Reply::Zip(archive::zip_manifest(&files, &manifest)?));
    }
    if action == "putbackup" {
        let save_uuid =
            Uuid::parse_str(&text(headers, "save")?).map_err(|_| Error::new("err.cloudPath"))?;
        let dir = instance
            .join("backup")
            .join("saves")
            .join(save_uuid.to_string());
        fs::create_dir_all(&dir)?;
        // 带包体：客户端把本地存档打包传上来，原样存成一份历史备份。
        // 不带包体：把云端当前版本另存一份，老客户端与界面里的「上传当前存档为备份」走这条
        let name = format!("{}.zip", Utc::now().timestamp_millis());
        let target = dir.join(&name);
        if body.is_empty() {
            let files = instance
                .join("saves")
                .join(save_uuid.to_string())
                .join("files");
            if !files.is_dir() {
                return Err(Error::new("err.cloudMissing"));
            }
            // 清单走缓存：这份存档已经读过一次就不用重算哈希
            let manifest = store
                .saves_of(&instance)?
                .get(&save_uuid.to_string())
                .map(|meta| meta.files.clone())
                .unwrap_or_default();
            if manifest.is_empty() {
                return Err(Error::new("err.cloudMissing"));
            }
            // 几个 GB 的存档直接流式写盘，不进内存
            let temp = dir.join(format!("{name}.part"));
            archive::zip_manifest_to(&files, &manifest, &temp)?;
            fs::rename(&temp, &target)?;
        } else {
            // 客户端传上来的包可能有几个 GB：先存成一份，只读目录结构校验
            let temp = dir.join(format!("{name}.part"));
            let upload = body.path(&temp)?;
            archive::validate_zip_file(&upload)?;
            if upload != target {
                fs::copy(&upload, &target)?;
            }
            if temp.exists() {
                let _ = fs::remove_file(&temp);
            }
        }
        let size = target.metadata()?.len();
        let time = Utc::now().to_rfc3339();
        store.check_quota(&account, quota, 0, size)?;
        // 备注与时间单独记一份，列表里不用再读压缩包
        let meta = json!({"Time": time, "Note": text(headers, "note")?});
        fs::write(
            dir.join(format!("{}.json", name.trim_end_matches(".zip"))),
            serde_json::to_vec(&meta)?,
        )?;
        // 备份属于某份存档：还没有云端存档记录时补一条，列表里才看得见
        let save_dir = instance.join("saves").join(save_uuid.to_string());
        fs::create_dir_all(&save_dir)?;
        let info_path = save_dir.join("save.json");
        let mut info: SaveInfo = load(&info_path)?;
        if info.name.is_empty() {
            info.name = text(headers, "name")?;
        }
        if info.time.is_empty() {
            info.time = Utc::now().to_rfc3339();
        }
        save(&info_path, &info)?;
        // 备份只刷新备份表：传一份备份不该为整份存档重算哈希
        store.refresh_backups(&instance, &save_uuid.to_string())?;
        if store
            .saves_of(&instance)?
            .get(&save_uuid.to_string())
            .is_none()
        {
            store.refresh_save(&instance, &save_uuid.to_string())?;
        }
        return done(Reply::Json(
            json!({"res":100,"name":name,"size":size,"time":time}),
        ));
    }
    if action == "listbackups" {
        let save_uuid = text(headers, "save")?;
        let mut list = Vec::new();
        for backup in store.backups_of(&instance, &save_uuid)?.iter() {
            list.push(json!({
                "Name": backup.name,
                "Size": backup.size,
                "Time": backup.time,
                "Note": backup.note,
            }));
        }
        return done(Reply::Json(json!({"res":100,"list":list})));
    }
    if action == "pullbackup" || action == "deletebackup" {
        let save_uuid =
            Uuid::parse_str(&text(headers, "save")?).map_err(|_| Error::new("err.cloudPath"))?;
        let name = text(headers, "backup")?;
        archive::validate_name(name.trim_end_matches(".zip"))?;
        let file = instance
            .join("backup")
            .join("saves")
            .join(save_uuid.to_string())
            .join(&name);
        if !file.is_file() {
            return Err(Error::new("err.cloudMissing"));
        }
        if action == "pullbackup" {
            return done(Reply::File(file));
        }
        fs::remove_file(&file)?;
        // 同名的备注文件一起删掉，否则列表里会留下没有包的条目
        let _ = fs::remove_file(file.with_extension("json"));
        store.invalidate_usage(&account);
        store.refresh_backups(&instance, &save_uuid.to_string())?;
        return done(ok());
    }
    if action == "deletesave" {
        let save_uuid =
            Uuid::parse_str(&text(headers, "save")?).map_err(|_| Error::new("err.cloudPath"))?;
        let dir = instance.join("saves").join(save_uuid.to_string());
        if dir.is_dir() {
            fs::remove_dir_all(dir)?;
        }
        let backup = instance
            .join("backup")
            .join("saves")
            .join(save_uuid.to_string());
        if backup.is_dir() {
            fs::remove_dir_all(backup)?;
        }
        store.invalidate_usage(&account);
        store.drop_save(&instance, &save_uuid.to_string());
        store.drop_backups(&instance, &save_uuid.to_string());
        return done(ok());
    }
    Ok(None)
}
