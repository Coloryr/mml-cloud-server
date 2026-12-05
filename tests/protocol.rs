use mml_cloud_server::cloud::{
    Manifest, archive,
    client::{Client, Settings},
};
use mml_cloud_server::Config;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::PathBuf, time::Duration};
use uuid::Uuid;

const SERVER: &str = "server-secret-123456789";
const CLIENT: &str = "client-secret-123456789";
const OTHER: &str = "other-client-1234567890";

/// 持有隔离数据目录与本机 HTTP 服务的测试句柄。
struct Server {
    /// 本用例的临时数据目录。
    root: PathBuf,
    /// 随机端口上的服务地址。
    url: String,
    /// 正常停止监听并等待现有请求结束。
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    /// 用例中断时取消服务，重启时等待数据目录锁释放。
    task: Option<tokio::task::JoinHandle<()>>,
}
impl Drop for Server {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}
impl Server {
    async fn start(quota: u64) -> Self {
        let root = mml_cloud_server::testutil::temp_path(format!("cloud-http-{}", Uuid::new_v4()));
        Self::start_at(root, quota).await
    }
    async fn start_at(root: PathBuf, quota: u64) -> Self {
        fs::create_dir_all(&root).unwrap();
        let router = mml_cloud_server::router(Config {
            listen: String::new(),
            data_dir: root.join("data"),
            server_key: SERVER.into(),
            public_url: String::new(),
            clients: BTreeMap::from([(CLIENT.into(), quota), (OTHER.into(), quota)]),
            names: BTreeMap::new(),
        })
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        Self {
            root,
            url,
            stop: Some(stop),
            task: Some(task),
        }
    }
    async fn restart(mut self, quota: u64) -> Self {
        self.stop.take().unwrap().send(()).unwrap();
        // 等待连接任务结束，避免旧服务尚未释放数据目录锁。
        tokio::time::timeout(Duration::from_secs(5), self.task.take().unwrap())
            .await
            .expect("server shutdown timed out")
            .unwrap();
        Self::start_at(self.root.clone(), quota).await
    }
    fn client(&self, key: &str) -> Client {
        Client::new(Settings {
            server: self.url.clone(),
            server_key: SERVER.into(),
            client_key: key.into(),
        })
        .unwrap()
    }
    fn post(&self, endpoint: &str, uuid: &str, name: &str) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .post(format!("{}/{}", self.url, endpoint))
            .timeout(Duration::from_secs(5))
            .header("serverkey", SERVER)
            .header("clientkey", CLIENT)
            .header("MML", "MML/0.1")
            .header("uuid", uuid)
            .header("name", name)
    }
}

#[tokio::test]
async fn real_http_roundtrip_delete_no_change_and_client_isolation() {
    let server = Server::start(1024 * 1024).await;
    let uuid = Uuid::new_v4().to_string();
    let client = server.client(CLIENT);
    assert!(!client.state(&uuid).await.unwrap().have);
    client.set_enabled(&uuid, "测试实例", true).await.unwrap();
    let source = server.root.join("source");
    fs::create_dir_all(source.join("region")).unwrap();
    fs::write(source.join("level.dat"), b"first").unwrap();
    fs::write(source.join("region/deleted.mca"), b"old").unwrap();
    assert!(client.upload(&uuid, "新的世界", &source).await.unwrap());
    assert!(!client.upload(&uuid, "新的世界", &source).await.unwrap());
    assert_eq!(client.worlds(&uuid).await.unwrap()[0].name, "新的世界");
    let target = server.root.join("target");
    let backups = server.root.join("backups");
    assert!(
        client
            .download(&uuid, "新的世界", &target, &backups)
            .await
            .unwrap()
    );
    assert!(
        !client
            .download(&uuid, "新的世界", &target, &backups)
            .await
            .unwrap()
    );
    fs::remove_file(source.join("region/deleted.mca")).unwrap();
    fs::write(source.join("level.dat"), b"second").unwrap();
    client.upload(&uuid, "新的世界", &source).await.unwrap();
    assert!(
        client
            .download(&uuid, "新的世界", &target, &backups)
            .await
            .unwrap()
    );
    assert_eq!(
        archive::scan(&target).unwrap(),
        archive::scan(&source).unwrap()
    );
    assert!(!target.join("region/deleted.mca").exists());
    assert_eq!(
        fs::read(
            fs::read_dir(&backups)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path()
                .join("level.dat")
        )
        .unwrap(),
        b"first"
    );
    assert!(!server.client(OTHER).state(&uuid).await.unwrap().have);
    assert_eq!(
        server.client(OTHER).worlds(&uuid).await.unwrap_err().key,
        "err.cloudNotEnabled"
    );
    client.delete(&uuid, "新的世界").await.unwrap();
    assert!(client.worlds(&uuid).await.unwrap().is_empty());
}

#[tokio::test]
async fn wrong_keys_and_disabled_instance_are_rejected() {
    let server = Server::start(1024 * 1024).await;
    assert_eq!(
        server
            .client("unregistered-secret")
            .storage()
            .await
            .unwrap_err()
            .key,
        "err.cloudAuth"
    );
    let response = reqwest::Client::new()
        .post(format!("{}/check", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.json::<Value>().await.unwrap()["res"], 300);
    let uuid = Uuid::new_v4().to_string();
    let client = server.client(CLIENT);
    client.set_enabled(&uuid, "test", true).await.unwrap();
    client.set_enabled(&uuid, "test", false).await.unwrap();
    assert!(!client.state(&uuid).await.unwrap().have);
    assert_eq!(
        client.worlds(&uuid).await.unwrap_err().key,
        "err.cloudNotEnabled"
    );
}

#[tokio::test]
async fn quota_rejection_keeps_last_good_snapshot_and_stale_revision_conflicts() {
    let server = Server::start(2048).await;
    let uuid = Uuid::new_v4().to_string();
    let client = server.client(CLIENT);
    client.set_enabled(&uuid, "test", true).await.unwrap();
    let source = server.root.join("world");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("level.dat"), b"small").unwrap();
    client.upload(&uuid, "world", &source).await.unwrap();
    let before = client.worlds(&uuid).await.unwrap()[0].files.clone();
    fs::write(source.join("large"), vec![7u8; 4096]).unwrap();
    assert_eq!(
        client
            .upload(&uuid, "world", &source)
            .await
            .unwrap_err()
            .key,
        "err.cloudQuota"
    );
    assert_eq!(client.worlds(&uuid).await.unwrap()[0].files, before);
    let body = archive::delta(&source, &archive::scan(&source).unwrap(), &Manifest::new())
        .unwrap()
        .unwrap();
    let response = server
        .post("putworld", &uuid, "world")
        .header("if-match", "stale-revision")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.json::<Value>().await.unwrap()["res"], 105);
    assert!(client.storage().await.unwrap().used < 2048);
}

#[tokio::test]
async fn config_endpoints_and_instance_list_use_colormc_wire_format() {
    let server = Server::start(1024 * 1024).await;
    let uuid = Uuid::new_v4().to_string();
    server
        .client(CLIENT)
        .set_enabled(&uuid, "config-test", true)
        .await
        .unwrap();
    let source = server.root.join("config");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("options.txt"), b"guiScale:2").unwrap();
    let bytes = archive::delta(&source, &archive::scan(&source).unwrap(), &Manifest::new())
        .unwrap()
        .unwrap();
    let put = server
        .post("putconfig", &uuid, "")
        .body(bytes)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(put["res"], 100);
    assert!(put["time"].is_string());
    let downloaded = server.post("pullconfig", &uuid, "").send().await.unwrap();
    assert_eq!(downloaded.headers()["content-type"], "application/zip");
    let target = server.root.join("config-copy");
    archive::apply(
        &target,
        &downloaded.bytes().await.unwrap(),
        &server.root.join("backup"),
    )
    .unwrap();
    assert_eq!(
        archive::scan(&source).unwrap(),
        archive::scan(&target).unwrap()
    );
    let list = server
        .post("getlist", "", "")
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(list["list"][0], json!({"UUID":uuid,"Name":"config-test"}));
}

#[tokio::test]
async fn concurrent_uploads_from_one_revision_commit_only_one_complete_snapshot() {
    let server = Server::start(1024 * 1024).await;
    let uuid = Uuid::new_v4().to_string();
    let client = server.client(CLIENT);
    client.set_enabled(&uuid, "test", true).await.unwrap();
    let source = server.root.join("original");
    fs::create_dir_all(source.join("region")).unwrap();
    fs::write(source.join("level.dat"), b"original").unwrap();
    fs::write(source.join("region/old.mca"), b"remove").unwrap();
    fs::write(source.join("unchanged.dat"), b"keep").unwrap();
    client.upload(&uuid, "world", &source).await.unwrap();
    let original = archive::scan(&source).unwrap();
    let candidates = [server.root.join("left"), server.root.join("right")];
    let mut updates = Vec::new();
    for (index, path) in candidates.iter().enumerate() {
        fs::create_dir_all(path.join("region")).unwrap();
        fs::write(path.join("level.dat"), format!("candidate-{index}")).unwrap();
        fs::write(path.join(format!("region/{index}.mca")), [index as u8; 32]).unwrap();
        fs::write(path.join("unchanged.dat"), b"keep").unwrap();
        let bytes = archive::delta(path, &archive::scan(path).unwrap(), &original)
            .unwrap()
            .unwrap();
        updates.push(
            server
                .post("putworld", &uuid, "world")
                .header("if-match", mml_cloud_server::cloud::revision(&original))
                .body(bytes),
        );
    }
    let right = updates.pop().unwrap();
    let left = updates.pop().unwrap();
    let (left, right) = tokio::join!(left.send(), right.send());
    let mut codes = Vec::new();
    for response in [left.unwrap(), right.unwrap()] {
        codes.push(
            response.json::<Value>().await.unwrap()["res"]
                .as_u64()
                .unwrap(),
        );
    }
    assert!(
        codes == [100, 105] || codes == [105, 100],
        "unexpected concurrent upload results: {codes:?}"
    );
    let winner = usize::from(codes[1] == 100);
    let expected = archive::scan(&candidates[winner]).unwrap();
    assert_eq!(client.worlds(&uuid).await.unwrap()[0].files, expected);
    let target = server.root.join("download");
    client
        .download(&uuid, "world", &target, &server.root.join("backups"))
        .await
        .unwrap();
    assert_eq!(archive::scan(&target).unwrap(), expected);
    assert_eq!(fs::read(target.join("unchanged.dat")).unwrap(), b"keep");
    assert!(!target.join("region/old.mca").exists());
    assert!(!target.join(format!("region/{}.mca", 1 - winner)).exists());
}

#[tokio::test]
async fn concurrent_world_uploads_cannot_exceed_account_quota() {
    let quota = 2048;
    let server = Server::start(quota).await;
    let uuid = Uuid::new_v4().to_string();
    let client = server.client(CLIENT);
    client.set_enabled(&uuid, "test", true).await.unwrap();
    let candidates = [server.root.join("left"), server.root.join("right")];
    let names = ["left-world", "right-world"];
    let mut updates = Vec::new();
    for (index, path) in candidates.iter().enumerate() {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("level.dat"), vec![index as u8; 1200]).unwrap();
        let bytes = archive::delta(path, &archive::scan(path).unwrap(), &Manifest::new())
            .unwrap()
            .unwrap();
        updates.push(
            server
                .post("putworld", &uuid, names[index])
                .header("if-match", mml_cloud_server::cloud::revision(&Manifest::new()))
                .body(bytes),
        );
    }
    let right = updates.pop().unwrap();
    let left = updates.pop().unwrap();
    let (left, right) = tokio::join!(left.send(), right.send());
    let mut codes = Vec::new();
    for response in [left.unwrap(), right.unwrap()] {
        codes.push(
            response.json::<Value>().await.unwrap()["res"]
                .as_u64()
                .unwrap(),
        );
    }
    assert!(
        codes == [100, 104] || codes == [104, 100],
        "unexpected concurrent quota results: {codes:?}"
    );
    let winner = usize::from(codes[1] == 100);
    let worlds = client.worlds(&uuid).await.unwrap();
    assert_eq!(worlds.len(), 1);
    assert_eq!(worlds[0].name, names[winner]);
    assert_eq!(worlds[0].files, archive::scan(&candidates[winner]).unwrap());
    let storage = client.storage().await.unwrap();
    assert!(storage.used >= 1200 && storage.used <= quota);
    assert_eq!(storage.size, quota);
    assert_eq!(
        server
            .post("getworldfiles", &uuid, names[1 - winner])
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["res"],
        102
    );
    assert_eq!(
        fs::read_dir(server.root.join("data/staging"))
            .unwrap()
            .count(),
        0
    );
    client.delete(&uuid, names[winner]).await.unwrap();
    assert!(
        client
            .upload(&uuid, names[1 - winner], &candidates[1 - winner])
            .await
            .unwrap()
    );
    assert_eq!(
        client.worlds(&uuid).await.unwrap()[0].name,
        names[1 - winner]
    );
    assert!(client.storage().await.unwrap().used <= quota);
}

#[tokio::test]
async fn restart_preserves_worlds_enabled_state_and_storage_usage() {
    let quota = 32 * 1024;
    let server = Server::start(quota).await;
    let active = Uuid::new_v4().to_string();
    let paused = Uuid::new_v4().to_string();
    let client = server.client(CLIENT);
    let source = server.root.join("world");
    fs::create_dir_all(source.join("region")).unwrap();
    fs::write(source.join("level.dat"), b"saved before restart").unwrap();
    fs::write(source.join("region/r.0.0.mca"), [7; 128]).unwrap();
    for uuid in [&active, &paused] {
        client.set_enabled(uuid, "persistent", true).await.unwrap();
        client.upload(uuid, "world", &source).await.unwrap();
    }
    let active_worlds = serde_json::to_value(client.worlds(&active).await.unwrap()).unwrap();
    let paused_worlds = serde_json::to_value(client.worlds(&paused).await.unwrap()).unwrap();
    client
        .set_enabled(&paused, "persistent", false)
        .await
        .unwrap();
    let storage_before = client.storage().await.unwrap();
    drop(client);

    let server = server.restart(quota).await;
    let client = server.client(CLIENT);
    assert!(client.state(&active).await.unwrap().have);
    assert!(!client.state(&paused).await.unwrap().have);
    assert_eq!(
        client.worlds(&paused).await.unwrap_err().key,
        "err.cloudNotEnabled"
    );
    assert_eq!(
        serde_json::to_value(client.worlds(&active).await.unwrap()).unwrap(),
        active_worlds
    );
    let storage_after = client.storage().await.unwrap();
    assert_eq!(storage_after.used, storage_before.used);
    assert_eq!(storage_after.size, quota);
    assert_eq!(server.client(OTHER).storage().await.unwrap().used, 0);
    client
        .set_enabled(&paused, "persistent", true)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(client.worlds(&paused).await.unwrap()).unwrap(),
        paused_worlds
    );
    for uuid in [&active, &paused] {
        let target = server.root.join(format!("restored-{uuid}"));
        assert!(
            client
                .download(uuid, "world", &target, &server.root.join("backups"))
                .await
                .unwrap()
        );
        assert_eq!(
            archive::scan(&target).unwrap(),
            archive::scan(&source).unwrap()
        );
    }
}

#[tokio::test]
async fn instance_config_sync_roundtrip_ignores_saves() {
    let server = Server::start(1024 * 1024).await;
    let uuid = Uuid::new_v4().to_string();
    let client = server.client(CLIENT);
    client.set_enabled(&uuid, "instance", true).await.unwrap();

    let source = server.root.join("instance");
    fs::create_dir_all(source.join(".minecraft/config")).unwrap();
    fs::create_dir_all(source.join(".minecraft/mods")).unwrap();
    fs::create_dir_all(source.join(".minecraft/saves/world")).unwrap();
    fs::write(source.join(".minecraft/config/a.toml"), b"a=1").unwrap();
    fs::write(source.join(".minecraft/mods/mod.jar"), b"jar").unwrap();
    fs::write(source.join(".minecraft/saves/world/level.dat"), b"save").unwrap();
    let paths = [".minecraft/config", ".minecraft/mods"];

    let manifest = archive::scan_paths(&source, &paths).unwrap();
    assert!(client.upload_config(&uuid, &source, &manifest).await.unwrap());
    assert!(!client.upload_config(&uuid, &source, &manifest).await.unwrap());
    let info = client.config_info(&uuid).await.unwrap();
    assert_eq!(info.files, 2);
    assert_eq!(info.revision.len(), 40);
    assert!(info.size > 0);
    let files = client.config_files(&uuid).await.unwrap();
    assert!(files.contains_key(".minecraft/config/a.toml"));
    assert!(!files.contains_key(".minecraft/saves/world/level.dat"));

    let body = archive::delta(&source, &manifest, &Manifest::new())
        .unwrap()
        .unwrap();
    let stale = server
        .post("putconfig", &uuid, "")
        .header("if-match", "stale")
        .body(body)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(stale["res"], 105);

    let target = server.root.join("instance-download");
    fs::create_dir_all(target.join(".minecraft/config")).unwrap();
    fs::write(target.join(".minecraft/config/old.toml"), b"old").unwrap();
    let local = archive::scan_paths(&target, &paths).unwrap();
    assert!(
        client
            .download_config(&uuid, &target, &server.root.join("backups"), &local)
            .await
            .unwrap()
    );
    assert_eq!(
        fs::read(target.join(".minecraft/config/a.toml")).unwrap(),
        b"a=1"
    );
    assert_eq!(
        fs::read(target.join(".minecraft/mods/mod.jar")).unwrap(),
        b"jar"
    );
    assert!(!target.join(".minecraft/config/old.toml").exists());
    assert!(!target.join(".minecraft/saves").exists());
    let local = archive::scan_paths(&target, &paths).unwrap();
    assert!(
        !client
            .download_config(&uuid, &target, &server.root.join("backups"), &local)
            .await
            .unwrap()
    );
    assert!(fs::read_dir(server.root.join("backups")).unwrap().count() > 0);
}

#[tokio::test]
async fn save_backups_keep_full_snapshots_and_metadata() {
    let server = Server::start(4 * 1024 * 1024).await;
    let uuid = Uuid::new_v4().to_string();
    let client = server.client(CLIENT);
    client.set_enabled(&uuid, "world", true).await.unwrap();

    let source = server.root.join("world");
    fs::create_dir_all(source.join("region")).unwrap();
    fs::write(source.join("level.dat"), b"first").unwrap();
    fs::write(source.join("icon.png"), b"png").unwrap();
    client.upload(&uuid, "world", &source).await.unwrap();

    let worlds = client.worlds(&uuid).await.unwrap();
    assert_eq!(worlds.len(), 1);
    assert!(!worlds[0].icon.is_empty());
    assert!(worlds[0].size > 0);
    assert_eq!(worlds[0].backups, 0);

    let backup = client
        .upload_world_backup(&uuid, "world", &source, "首通")
        .await
        .unwrap();
    assert_eq!(backup.note, "首通");
    assert!(backup.size > 0);
    assert!(!backup.icon.is_empty());
    assert_eq!(client.worlds(&uuid).await.unwrap()[0].backups, 1);

    fs::write(source.join("level.dat"), b"second").unwrap();
    client.upload(&uuid, "world", &source).await.unwrap();
    let backups = client.world_backups(&uuid, "world").await.unwrap();
    assert_eq!(backups.len(), 1);
    assert_eq!(backups[0].id, backup.id);
    assert_eq!(backups[0].note, "首通");

    let target = server.root.join("restore");
    client
        .download_world_backup(
            &uuid,
            "world",
            &backup.id,
            &target,
            &server.root.join("restore-backup"),
        )
        .await
        .unwrap();
    assert_eq!(fs::read(target.join("level.dat")).unwrap(), b"first");
    assert_eq!(fs::read(target.join("icon.png")).unwrap(), b"png");

    client
        .delete_world_backup(&uuid, "world", &backup.id)
        .await
        .unwrap();
    assert!(
        client
            .world_backups(&uuid, "world")
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(client.worlds(&uuid).await.unwrap()[0].backups, 0);
}

#[tokio::test]
async fn instance_list_returns_created_instance() {
    let server = Server::start(1024 * 1024).await;
    let client = server.client(CLIENT);
    let remote = Uuid::new_v4().to_string();
    client.set_enabled(&remote, "列表实例", true).await.unwrap();
    let list = client.instances().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].uuid, remote);
    assert_eq!(list[0].name, "列表实例");
}

#[tokio::test]
async fn full_instance_flow_creates_config_save_and_backup() {
    let server = Server::start(16 * 1024 * 1024).await;
    let client = server.client(CLIENT);
    let remote = Uuid::new_v4().to_string();
    client.set_enabled(&remote, "测试实例", true).await.unwrap();

    let source = server.root.join("instance");
    fs::create_dir_all(source.join(".minecraft/config")).unwrap();
    fs::create_dir_all(source.join(".minecraft/mods")).unwrap();
    fs::create_dir_all(source.join(".minecraft/resourcepacks")).unwrap();
    fs::create_dir_all(source.join(".minecraft/saves/world/region")).unwrap();
    fs::write(source.join(".minecraft/config/new.toml"), b"new=1").unwrap();
    fs::write(source.join(".minecraft/mods/mod.jar"), b"jar").unwrap();
    fs::write(source.join(".minecraft/resourcepacks/pack.zip"), b"pack").unwrap();
    fs::write(source.join(".minecraft/options.txt"), b"lang:zh_cn").unwrap();
    fs::write(source.join(".minecraft/saves/world/level.dat"), b"first").unwrap();
    fs::write(source.join("game.json"), b"{\"Name\":\"test\",\"Version\":\"1.20.1\"}").unwrap();

    let paths = [
        "game.json",
        ".minecraft/config",
        ".minecraft/mods",
        ".minecraft/resourcepacks",
        ".minecraft/options.txt",
    ];
    let manifest = archive::scan_paths(&source, &paths).unwrap();
    assert!(
        client
            .upload_config(&remote, &source, &manifest)
            .await
            .unwrap()
    );

    let saves = source.join(".minecraft/saves/world");
    assert!(client.upload(&remote, "world", &saves).await.unwrap());

    let target = server.root.join("target-instance");
    fs::create_dir_all(target.join(".minecraft/config")).unwrap();
    fs::write(target.join(".minecraft/config/old.toml"), b"old").unwrap();
    let local = archive::scan_paths(&target, &paths).unwrap();
    assert!(
        client
            .download_config(&remote, &target, &server.root.join("backups"), &local)
            .await
            .unwrap()
    );
    assert_eq!(
        fs::read(target.join(".minecraft/config/new.toml")).unwrap(),
        b"new=1"
    );
    assert_eq!(
        fs::read(target.join(".minecraft/mods/mod.jar")).unwrap(),
        b"jar"
    );
    assert_eq!(
        fs::read(target.join(".minecraft/resourcepacks/pack.zip")).unwrap(),
        b"pack"
    );
    assert!(!target.join(".minecraft/config/old.toml").exists());
    assert!(!target.join(".minecraft/saves").exists());
    assert!(target.join("game.json").is_file());

    let save_target = server.root.join("target-save");
    assert!(
        client
            .download(&remote, "world", &save_target, &server.root.join("backups"))
            .await
            .unwrap()
    );
    assert_eq!(
        fs::read(save_target.join("level.dat")).unwrap(),
        b"first"
    );

    let backup = client
        .upload_world_backup(&remote, "world", &saves, "测试备份")
        .await
        .unwrap();
    fs::write(saves.join("level.dat"), b"second").unwrap();
    assert!(client.upload(&remote, "world", &saves).await.unwrap());
    assert_eq!(
        client.world_backups(&remote, "world").await.unwrap()[0].note,
        "测试备份"
    );

    let restore = server.root.join("restore-save");
    client
        .download_world_backup(&remote, "world", &backup.id, &restore, &server.root.join("restore-backups"))
        .await
        .unwrap();
    assert_eq!(fs::read(restore.join("level.dat")).unwrap(), b"first");

    client
        .delete_world_backup(&remote, "world", &backup.id)
        .await
        .unwrap();
    assert!(
        client
            .world_backups(&remote, "world")
            .await
            .unwrap()
            .is_empty()
    );
}

#[test]
fn generated_link_roundtrips_server_and_client_keys() {
    let config = Config {
        listen: "0.0.0.0:48080".into(),
        data_dir: PathBuf::from("data"),
        server_key: SERVER.into(),
        public_url: "https://cloud.example.com/".into(),
        clients: BTreeMap::from([(CLIENT.into(), 1024)]),
        names: BTreeMap::new(),
    };
    let link = mml_cloud_server::link_for(&config, CLIENT).unwrap();
    let decoded = mml_cloud_server::cloud::link::decode(&link).unwrap();
    assert_eq!(decoded.settings.server, "https://cloud.example.com");
    assert_eq!(decoded.settings.server_key, SERVER);
    assert_eq!(decoded.settings.client_key, CLIENT);
    assert!(mml_cloud_server::link_for(&config, OTHER).is_none());
}

#[tokio::test]
async fn backup_restore_removes_files_added_after_backup() {
    let server = Server::start(1024 * 1024).await;
    let uuid = Uuid::new_v4().to_string();
    let client = server.client(CLIENT);
    client.set_enabled(&uuid, "备份还原", true).await.unwrap();

    let dir = server.root.join("world");
    fs::create_dir_all(dir.join("region")).unwrap();
    fs::write(dir.join("level.dat"), b"v1").unwrap();
    fs::write(dir.join("region/a.mca"), b"a").unwrap();
    client.upload(&uuid, "w1", &dir).await.unwrap();

    let backup = client
        .upload_world_backup(&uuid, "w1", &dir, "备份")
        .await
        .unwrap();

    // 备份之后又玩了一段：改旧文件、加新文件
    fs::write(dir.join("level.dat"), b"v2").unwrap();
    fs::write(dir.join("region/new.mca"), b"new").unwrap();

    let backups = server.root.join("restore-backups");
    client
        .download_world_backup(&uuid, "w1", &backup.id, &dir, &backups)
        .await
        .unwrap();

    assert_eq!(fs::read(dir.join("level.dat")).unwrap(), b"v1");
    assert!(dir.join("region/a.mca").exists());
    assert!(
        !dir.join("region/new.mca").exists(),
        "备份之后新增的文件应随还原一起删除"
    );

    // 已经和备份一致：再还原一次按无变化处理
    client
        .download_world_backup(&uuid, "w1", &backup.id, &dir, &backups)
        .await
        .unwrap();
}

#[tokio::test]
async fn delete_instance_clears_files_and_allows_recreate() {
    let server = Server::start(1024 * 1024).await;
    let uuid = Uuid::new_v4().to_string();
    let client = server.client(CLIENT);
    client.set_enabled(&uuid, "删除测试", true).await.unwrap();
    client
        .put_file(&uuid, "config/a.txt", b"x".to_vec())
        .await
        .unwrap();
    assert!(client.get_file(&uuid, "config/a.txt").await.unwrap().is_some());

    client.delete_instance(&uuid).await.unwrap();
    assert!(!client.state(&uuid).await.unwrap().have);
    assert!(client.instances().await.unwrap().is_empty());

    // 删掉之后同名重建是干净的一份
    client.set_enabled(&uuid, "删除测试", true).await.unwrap();
    assert!(client.get_file(&uuid, "config/a.txt").await.unwrap().is_none());
}

#[tokio::test]
async fn requests_without_launcher_header_are_rejected() {
    let server = Server::start(1024 * 1024).await;
    let uuid = Uuid::new_v4().to_string();
    // 没有客户端标识：哪怕密钥都对，网关也拒
    let response = reqwest::Client::new()
        .post(format!("{}/check", server.url))
        .timeout(Duration::from_secs(5))
        .header("serverkey", SERVER)
        .header("clientkey", CLIENT)
        .header("uuid", &uuid)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

    // 冒充的标识也不行
    let response = reqwest::Client::new()
        .post(format!("{}/check", server.url))
        .timeout(Duration::from_secs(5))
        .header("serverkey", SERVER)
        .header("clientkey", CLIENT)
        .header("MML", "Browser/1.0")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

    // 客户端本身照常可用
    let client = server.client(CLIENT);
    assert!(client.state(&uuid).await.is_ok());
}
