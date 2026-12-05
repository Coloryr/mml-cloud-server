//! 实例层面的动作：校验、用量、实例列表，以及启停与删除

use super::*;

/// 处理不需要实例目录的动作
///
/// - store: 已绑定数据目录的存储
/// - account: 账号目录
/// - quota: 这个客户端密钥的配额
/// - action: 动作名
///
/// # 返回值
///
/// 处理了返回响应；`None` 表示这个动作要按实例走
pub(super) fn before(
    store: &mut Store,
    account: &Path,
    quota: u64,
    action: &str,
) -> Result<Option<Reply>> {
    match action {
        "check" => return Ok(Some(ok())),
        "getstate" => {
            // 用量走缓存：全盘扫一遍在万级文件时要两秒，每次状态查询都扫受不了
            return Ok(Some(Reply::Json(
                json!({"res":100,"use":store.usage_of(account)?,"size":quota}),
            )));
        }
        "getlist" => {
            let mut list = Vec::new();
            for entry in fs::read_dir(account)? {
                let entry = entry?;
                if entry.file_type()?.is_dir()
                    && Uuid::parse_str(&entry.file_name().to_string_lossy()).is_ok()
                {
                    let key = entry.path().join("instance.json");
                    let item = store.instance_of(&key)?;
                    list.push(json!({"UUID":entry.file_name().to_string_lossy(),"Name":item.name}));
                }
            }
            return Ok(Some(Reply::Json(json!({"res":100,"list":list}))));
        }
        _ => Ok(None),
    }
}

/// 启停、查询与删除一个实例
pub(super) fn handle(store: &mut Store, call: &Call<'_>) -> Result<Option<Reply>> {
    let action = call.action;
    let headers = call.headers;
    let account = call.account;
    let quota = call.quota;
    let instance = call.instance;
    let meta_path = call.meta_path;
    let mut meta = call.meta.clone();
    match action {
        "haveuuid" => {
            return Ok(Some(Reply::Json(
                json!({"res":100,"have":meta.enabled,"time":meta.time}),
            )));
        }
        "startuuid" => {
            meta.enabled = true;
            meta.name = name(headers)?;
            store.check_quota(
                account,
                quota,
                meta_path.metadata().map(|m| m.len()).unwrap_or(0),
                serde_json::to_vec(&meta)?.len() as u64,
            )?;
            fs::create_dir_all(instance)?;
            save(meta_path, &meta)?;
            store.set_instance(meta_path, &meta);
            return Ok(Some(ok()));
        }
        "stopuuid" => {
            if !meta_path.exists() {
                return Err(Error::new("err.cloudMissing"));
            }
            let old = meta_path.metadata().map(|item| item.len()).unwrap_or(0);
            meta.enabled = false;
            save(meta_path, &meta)?;
            let new = meta_path.metadata().map(|item| item.len()).unwrap_or(0);
            store.adjust_usage(account, old, new);
            store.set_instance(meta_path, &meta);
            return Ok(Some(ok()));
        }
        "deleteinstance" => {
            // 整份删除云端实例：配置、文件、存档与备份一起清掉
            remove(instance)?;
            store.invalidate_usage(account);
            store.drop_instance(instance);
            return Ok(Some(ok()));
        }
        _ => Ok(None),
    }
}
