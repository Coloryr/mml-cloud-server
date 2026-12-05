//! 模组清单、在线信息与单文件读写

use super::*;

pub(super) fn handle(store: &mut Store, call: &Call<'_>) -> Result<Option<Reply>> {
    let action = call.action;
    let headers = call.headers;
    let body = call.body;
    let account = call.account;
    let quota = call.quota;
    let instance = call.instance;
    // 模组 / 资源包：在线来源只记清单，其余文件存到 files/ 下
    if action == "putfiles" {
        let list = crate::cloud::files::CloudFiles::from_bytes(&body.read()?)?;
        let path = instance.join(MODS_MANIFEST);
        let old = path.metadata().map(|meta| meta.len()).unwrap_or(0);
        let bytes = list.to_bytes()?;
        store.check_quota(&account, quota, old, bytes.len() as u64)?;
        save(&path, &list)?;
        return done(ok());
    }
    if action == "getfiles" {
        let path = instance.join(MODS_MANIFEST);
        if !path.is_file() {
            return Err(Error::new("err.cloudMissing"));
        }
        return done(Reply::Bytes(fs::read(path)?));
    }
    if action == "putmodinfo" {
        let path = instance.join(MODINFO_FILE);
        let old = path.metadata().map(|meta| meta.len()).unwrap_or(0);
        let data = body.read()?;
        serde_json::from_slice::<serde_json::Value>(&data)?;
        store.check_quota(&account, quota, old, data.len() as u64)?;
        let temp = path.with_extension("json.new");
        fs::write(&temp, data)?;
        fs::rename(&temp, &path)?;
        return done(ok());
    }
    if action == "getmodinfo" {
        let path = instance.join(MODINFO_FILE);
        if !path.is_file() {
            return Err(Error::new("err.cloudMissing"));
        }
        return done(Reply::Bytes(fs::read(path)?));
    }
    if action == "putfile" {
        let relative = archive::relative_path(&text(headers, "path")?)?;
        let target = mod_file(&instance, &relative.to_string_lossy());
        let old = target.metadata().map(|meta| meta.len()).unwrap_or(0);
        store.check_quota(&account, quota, old, body.len()?)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        // 单文件可能有几个 GB：直接复制落盘，不进内存
        let temp = target.with_extension("cloud-tmp");
        body.copy_to(&temp)?;
        fs::rename(&temp, &target)?;
        return done(ok());
    }
    if action == "getfile" {
        let relative = archive::relative_path(&text(headers, "path")?)?;
        let target = mod_file(&instance, &relative.to_string_lossy());
        if !target.is_file() {
            return Err(Error::new("err.cloudMissing"));
        }
        // 单个文件可能有几个 GB，按文件流式回传
        return done(Reply::File(target));
    }
    if action == "deletefile" {
        let relative = archive::relative_path(&text(headers, "path")?)?;
        let target = mod_file(&instance, &relative.to_string_lossy());
        if target.is_file() {
            fs::remove_file(target)?;
            store.invalidate_usage(&account);
        }
        return done(ok());
    }
    Ok(None)
}
