//! 实例配置：清单、整包上传与差异下载

use super::*;

pub(super) fn handle(store: &mut Store, call: &Call<'_>) -> Result<Option<Reply>> {
    let action = call.action;
    let headers = call.headers;
    let body = call.body;
    let account = call.account;
    let quota = call.quota;
    let instance = call.instance;
    let meta_path = call.meta_path;
    let mut meta = call.meta.clone();
    if action == "getconfiginfo" {
        let config_meta = store.config_meta(&instance)?;
        if config_meta.files.is_empty() {
            return Err(Error::new("err.cloudMissing"));
        }
        // 身份文件是新建实例时启动器自己传的：只有它们说明还没有人传过配置，
        // 界面据 "owned" 决定「下载配置」能不能点
        let owned = config_meta
            .files
            .keys()
            .filter(|key| !IDENTITY_FILES.contains(&key.as_str()))
            .count();
        return done(Reply::Json(json!({
            "res": 100,
            "time": config_meta.time,
            "size": config_meta.size,
            "files": config_meta.files.len(),
            "owned": owned,
            "revision": revision(&config_meta.files),
        })));
    }
    if action == "getconfigfiles" {
        let config_meta = store.config_meta(&instance)?;
        if config_meta.files.is_empty() {
            return Err(Error::new("err.cloudMissing"));
        }
        return done(Reply::Json(json!({"res":100,"list":config_meta.files})));
    }
    if action == "putconfig" {
        let manifest = instance.join(CONFIG_MANIFEST);
        let current = store.config_meta(&instance)?;
        if let Some(expected) = headers.get("if-match").and_then(|v| v.to_str().ok())
            && expected != revision(&current.files)
        {
            return Err(Error::new("err.cloudConflict"));
        }
        let stage = store.staging()?;
        // 配置项散落在实例根，不能整目录替换：按当前清单把已有文件拷进暂存树再应用差异
        let tree = stage.0.join("tree");
        fs::create_dir_all(&tree)?;
        for key in current.files.keys() {
            let source = config_file(&instance, key);
            if !source.is_file() {
                continue;
            }
            let target = tree.join(archive::relative_path(key)?);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&source, &target)?;
        }
        let upload = body.path(&stage.0.join("body.zip"))?;
        archive::apply_file(&tree, &upload, &stage.0.join("apply-backup"))?;
        let files = archive::scan(&tree)?;
        let size = manifest_size(&tree, &files);
        let config_meta = ConfigMeta {
            time: Utc::now().to_rfc3339(),
            files,
            size,
        };
        store.check_quota(
            &account,
            quota,
            manifest_size(&instance, &current.files),
            config_meta.size,
        )?;
        // 逐文件搬回实例根。清单最后写：中途失败时旧清单仍指向完整的一份
        for key in config_meta.files.keys() {
            let target = instance.join(archive::relative_path(key)?);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(tree.join(archive::relative_path(key)?), target)?;
        }
        for key in current.files.keys() {
            if config_meta.files.contains_key(key) {
                continue;
            }
            let target = instance.join(archive::relative_path(key)?);
            if target.is_file() {
                fs::remove_file(target)?;
            }
        }
        fs::write(&manifest, serde_json::to_vec(&config_meta)?)?;
        meta.time = config_meta.time.clone();
        save(&meta_path, &meta)?;
        store.set_instance(&meta_path, &meta);
        let time = config_meta.time.clone();
        store.set_config_meta(&instance, config_meta);
        return done(Reply::Json(json!({"res":100,"time":time})));
    }
    if action == "pullconfig" {
        let config_meta = store.config_meta(&instance)?;
        if config_meta.files.is_empty() {
            return Err(Error::new("err.cloudMissing"));
        }
        let local: Manifest = if body.is_empty() {
            Manifest::new()
        } else {
            serde_json::from_slice(&body.read()?)?
        };
        return match archive::delta_where(&config_meta.files, &local, |key| {
            Ok(config_file(&instance, key))
        })? {
            Some(bytes) => Ok(Some(Reply::Zip(bytes))),
            None => Ok(Some(Reply::Json(json!({"res":103})))),
        };
    }
    Ok(None)
}
