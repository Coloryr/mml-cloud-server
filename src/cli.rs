//! 服务器管理命令：初始化配置、账户与空间、密钥与连接链接。

use mml_cloud_server::names::{
    i18,
    i18_items::{
        error_type::{ErrorData, ErrorType},
        info_type::InfoType,
    },
};
use mml_cloud_server::{
    Config, generate_key, human_size, link_for, mask_key, parse_size, read_config_raw,
    resolve_data_dir, write_config,
};
use std::{
    collections::BTreeMap,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

const DEFAULT_CONFIG: &str = "cloud-server.json";
const DEFAULT_QUOTA: &str = "1G";

/// 在服务进程里读标准输入，直接执行管理命令。
///
/// - `server`: 正在运行的服务，命令写回配置后从这里重载
/// - `config`: 配置文件路径，命令未带 `--config` 时自动补上
/// - `stop`: 收到 stop 后通知主线程优雅退出
pub fn console(
    server: Arc<mml_cloud_server::Server>,
    config: PathBuf,
    stop: tokio::sync::watch::Sender<bool>,
) {
    println!("{}", i18::get_info(InfoType::CloudServerCliConsole));
    let stdin = io::stdin();
    let interactive = stdin.is_terminal();
    let mut line = String::new();
    loop {
        if interactive {
            print!("> ");
            let _ = io::stdout().flush();
        }
        line.clear();
        match stdin.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        if matches!(text, "stop" | "quit" | "exit") {
            println!("{}", i18::get_info(InfoType::CloudServerCliStopping));
            let _ = stop.send(true);
            break;
        }
        if matches!(text, "help" | "?") {
            println!("{}", i18::get_info(InfoType::CloudServerCliConsoleHelp));
            continue;
        }
        // init 会重写整份配置，运行中只允许改账户与配额
        if text.split_whitespace().next() == Some("init") {
            report("init is not available while the server is running".into());
            continue;
        }
        let mut args: Vec<String> = text.split_whitespace().map(str::to_string).collect();
        // 控制台里新增账户时提示输入名称与配额；脚本管道输入则用默认值
        if interactive
            && args.first().map(String::as_str) == Some("account")
            && args.get(1).map(String::as_str) == Some("add")
        {
            if !has_option(&args, "name") {
                let Some(name) = ask_name(&stdin) else { break };
                args.push("--name".into());
                args.push(name);
            }
            if !has_option(&args, "quota") {
                let Some(quota) = ask_quota(&stdin) else { break };
                args.push("--quota".into());
                args.push(quota);
            }
        }
        if !args
            .iter()
            .any(|arg| arg == "--config" || arg.starts_with("--config="))
        {
            args.push("--config".into());
            args.push(config.display().to_string());
        }
        match run(&args) {
            Ok(()) => {
                if let Err(error) = server.reload() {
                    report(error.to_string());
                }
            }
            Err(error) => report(error),
        }
    }
}

fn report(error: String) {
    eprintln!(
        "{}",
        i18::get_error(ErrorType::CloudServerCli(ErrorData::from_error(error)))
    );
}

/// 执行一条管理命令，参数里不含可执行文件名。
///
/// - `args`: 命令与选项，如 `["account", "add", "--quota", "2G"]`
///
/// # 返回值
///
/// 成功时返回空结果；参数或 IO 出错时返回说明文本。
pub fn run(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str).unwrap_or("help") {
        "help" | "--help" | "-h" => {
            println!("{}", i18::get_info(InfoType::CloudServerCliHelp));
            Ok(())
        }
        "init" => init(args),
        "link" => link(args),
        "account" => account(args),
        "space" => space(args),
        "key" => key(args),
        other => Err(format!("unknown command: {other}")),
    }
}

pub(crate) fn option(args: &[String], name: &str) -> Option<String> {
    let flag = format!("--{name}");
    let prefix = format!("{flag}=");
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == &flag {
            return args.get(index + 1).cloned();
        }
        if let Some(value) = arg.strip_prefix(&prefix) {
            return Some(value.to_string());
        }
        index += 1;
    }
    None
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == &format!("--{name}"))
}

fn has_option(args: &[String], name: &str) -> bool {
    let flag = format!("--{name}");
    let prefix = format!("{flag}=");
    args.iter().any(|arg| arg == &flag || arg.starts_with(&prefix))
}

fn prompt(stdin: &io::Stdin, text: &str) -> Option<String> {
    print!("{text}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    match stdin.read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim().to_string()),
    }
}

fn ask_name(stdin: &io::Stdin) -> Option<String> {
    loop {
        let name = prompt(stdin, &i18::get_info(InfoType::CloudServerCliNamePrompt))?;
        if !name.is_empty() {
            return Some(name);
        }
    }
}

fn ask_quota(stdin: &io::Stdin) -> Option<String> {
    let value = prompt(stdin, &i18::get_info(InfoType::CloudServerCliQuotaPrompt))?;
    Some(if value.is_empty() {
        DEFAULT_QUOTA.into()
    } else {
        value
    })
}

fn first_positional(args: &[String], from: usize) -> Option<&str> {
    let mut skip = false;
    for arg in args.iter().skip(from) {
        if skip {
            skip = false;
            continue;
        }
        if let Some(rest) = arg.strip_prefix("--") {
            if !rest.contains('=') {
                skip = true;
            }
            continue;
        }
        return Some(arg.as_str());
    }
    None
}

fn config_path(args: &[String], fallback: usize) -> PathBuf {
    if let Some(value) = option(args, "config") {
        return PathBuf::from(value);
    }
    first_positional(args, fallback)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG))
}

fn load(path: &Path) -> Result<Config, String> {
    read_config_raw(path).map_err(|error| {
        if error.detail.is_empty() {
            error.key.to_string()
        } else {
            format!("{}: {}", error.key, error.detail)
        }
    })
}

fn save(path: &Path, config: &Config) -> Result<(), String> {
    write_config(path, config).map_err(|error| {
        if error.detail.is_empty() {
            error.key.to_string()
        } else {
            format!("{}: {}", error.key, error.detail)
        }
    })
}

fn account_used(data_dir: &Path, key: &str) -> u64 {
    mml_cloud_server::cloud::archive::disk_usage(
        &data_dir
            .join("accounts")
            .join(mml_cloud_server::cloud::sha1(key.as_bytes())),
    )
    .unwrap_or(0)
}

fn account_name(config: &Config, key: &str) -> String {
    config
        .names
        .get(key)
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .unwrap_or("-")
        .to_string()
}

fn print_link(config: &Config, key: &str) {
    if let Some(link) = link_for(config, key) {
        let client = config
            .names
            .get(key)
            .map(|name| name.trim())
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| mask_key(key));
        println!(
            "{}",
            i18::get_info(InfoType::CloudServerLink { client, link })
        );
    }
}

fn print_link_raw(config: &Config, key: &str) {
    if let Some(link) = link_for(config, key) {
        println!("{link}");
    }
}

fn init(args: &[String]) -> Result<(), String> {
    let path = config_path(args, 1);
    if path.exists() && !has_flag(args, "force") {
        return Err(format!(
            "{} already exists; add --force to overwrite",
            path.display()
        ));
    }
    let quota = parse_size(&option(args, "quota").unwrap_or_else(|| DEFAULT_QUOTA.into()))?;
    let listen = option(args, "listen").unwrap_or_else(|| "127.0.0.1:48080".into());
    let public_url = option(args, "public-url").unwrap_or_default();
    let server_key = option(args, "server-key").unwrap_or_else(generate_key);
    let client_key = option(args, "client-key").unwrap_or_else(generate_key);
    if server_key.len() < 16 || client_key.len() < 16 {
        return Err("keys must be at least 16 characters".into());
    }
    let name = option(args, "name")
        .map(|name| name.trim().to_string())
        .unwrap_or_default();
    let mut names = BTreeMap::new();
    if !name.is_empty() {
        names.insert(client_key.clone(), name);
    }
    let config = Config {
        listen,
        data_dir: PathBuf::from("data"),
        server_key,
        public_url,
        clients: BTreeMap::from([(client_key.clone(), quota)]),
        names,
    };
    save(&path, &config)?;
    println!(
        "{}",
        i18::get_info(InfoType::CloudServerCliInit {
            path: path.display().to_string(),
            key: client_key.clone(),
        })
    );
    print_link_raw(&config, &client_key);
    println!("{}", i18::get_info(InfoType::CloudServerLinkHelp));
    Ok(())
}

fn resolve_account<'a>(config: &'a Config, target: &str) -> Result<&'a String, String> {
    let target = target.trim();
    if let Some((key, _)) = config.clients.get_key_value(target) {
        return Ok(key);
    }
    let mut found: Option<&String> = None;
    for (key, name) in &config.names {
        if name.trim() != target {
            continue;
        }
        if found.is_some() {
            return Err(format!(
                "multiple accounts are named {target}; use the client key"
            ));
        }
        found = Some(key);
    }
    found.ok_or_else(|| format!("account not found: {target}"))
}

fn link(args: &[String]) -> Result<(), String> {
    let path = config_path(args, 1);
    let config = load(&path)?;
    let only = option(args, "client")
        .or_else(|| option(args, "name"))
        .or_else(|| {
            // 有 --config 时第一个位置参数就是账户；否则它是配置文件，账户在第二个
            let start = if option(args, "config").is_some() { 1 } else { 2 };
            first_positional(args, start).map(str::to_string)
        });
    if let Some(target) = only {
        let key = resolve_account(&config, &target)?;
        print_link_raw(&config, key);
        return Ok(());
    }
    if config.clients.is_empty() {
        return Err("no client accounts configured".into());
    }
    for key in config.clients.keys() {
        print_link(&config, key);
    }
    println!("{}", i18::get_info(InfoType::CloudServerLinkHelp));
    Ok(())
}

fn account(args: &[String]) -> Result<(), String> {
    match args.get(1).map(String::as_str).unwrap_or("list") {
        "list" => list(args),
        "add" => account_add(args),
        "remove" => account_remove(args),
        "quota" => account_quota(args),
        "link" => account_link(args),
        other => Err(format!("unknown account command: {other}")),
    }
}

fn list(args: &[String]) -> Result<(), String> {
    let path = config_path(args, 2);
    let config = load(&path)?;
    let data_dir = resolve_data_dir(&path, &config);
    if config.clients.is_empty() {
        println!("{}", i18::get_info(InfoType::CloudServerCliNoAccounts));
        return Ok(());
    }
    println!("{}", i18::get_info(InfoType::CloudServerCliAccountsHeader));
    for (key, quota) in &config.clients {
        println!(
            "{}",
            i18::get_info(InfoType::CloudServerCliAccount {
                name: account_name(&config, key),
                key: key.clone(),
                quota: human_size(*quota),
                used: human_size(account_used(&data_dir, key)),
            })
        );
    }
    Ok(())
}

fn account_add(args: &[String]) -> Result<(), String> {
    let path = config_path(args, 2);
    let mut config = load(&path)?;
    let key = option(args, "key").unwrap_or_else(generate_key);
    if key.len() < 16 {
        return Err("client key must be at least 16 characters".into());
    }
    if config.clients.contains_key(&key) {
        return Err(format!("client key already exists: {key}"));
    }
    let quota = parse_size(&option(args, "quota").unwrap_or_else(|| DEFAULT_QUOTA.into()))?;
    let name = option(args, "name")
        .map(|name| name.trim().to_string())
        .unwrap_or_default();
    config.clients.insert(key.clone(), quota);
    if name.is_empty() {
        config.names.remove(&key);
    } else {
        config.names.insert(key.clone(), name);
    }
    save(&path, &config)?;
    println!(
        "{}",
        i18::get_info(InfoType::CloudServerCliAccountAdded {
            name: account_name(&config, &key),
            key: key.clone(),
            quota: human_size(quota),
        })
    );
    print_link_raw(&config, &key);
    println!("{}", i18::get_info(InfoType::CloudServerLinkHelp));
    Ok(())
}

fn account_remove(args: &[String]) -> Result<(), String> {
    let path = config_path(args, 2);
    let mut config = load(&path)?;
    let key = option(args, "key").ok_or_else(|| "missing --key".to_string())?;
    if !config.clients.contains_key(&key) {
        return Err(format!("client key not found: {key}"));
    }
    let purge = has_flag(args, "purge");
    // 先删数据再改配置：删失败时账户仍然可用，不会留下无主数据
    if purge {
        let dir = resolve_data_dir(&path, &config)
            .join("accounts")
            .join(mml_cloud_server::cloud::sha1(key.as_bytes()));
        if dir.is_dir() {
            std::fs::remove_dir_all(&dir).map_err(|error| error.to_string())?;
        }
    }
    config.clients.remove(&key);
    config.names.remove(&key);
    save(&path, &config)?;
    if purge {
        println!(
            "{}",
            i18::get_info(InfoType::CloudServerCliPurged { key })
        );
    } else {
        println!(
            "{}",
            i18::get_info(InfoType::CloudServerCliAccountRemoved { key })
        );
    }
    Ok(())
}

fn account_link(args: &[String]) -> Result<(), String> {
    let path = config_path(args, 3);
    let config = load(&path)?;
    let target = first_positional(args, 2)
        .ok_or_else(|| "missing account name or client key".to_string())?;
    let key = resolve_account(&config, target)?;
    print_link_raw(&config, key);
    Ok(())
}

fn account_quota(args: &[String]) -> Result<(), String> {
    let path = config_path(args, 2);
    let mut config = load(&path)?;
    let key = option(args, "key").ok_or_else(|| "missing --key".to_string())?;
    let quota = parse_size(&option(args, "quota").ok_or_else(|| "missing --quota".to_string())?)?;
    if !config.clients.contains_key(&key) {
        return Err(format!("client key not found: {key}"));
    }
    config.clients.insert(key.clone(), quota);
    save(&path, &config)?;
    println!(
        "{}",
        i18::get_info(InfoType::CloudServerCliQuota {
            key,
            quota: human_size(quota),
        })
    );
    Ok(())
}

fn space(args: &[String]) -> Result<(), String> {
    let path = config_path(args, 1);
    let config = load(&path)?;
    let data_dir = resolve_data_dir(&path, &config);
    let used = mml_cloud_server::cloud::archive::disk_usage(&data_dir.join("accounts")).unwrap_or(0);
    let quota: u64 = config.clients.values().copied().sum();
    println!(
        "{}",
        i18::get_info(InfoType::CloudServerCliSpace {
            used: human_size(used),
            quota: human_size(quota),
            free: human_size(quota.saturating_sub(used)),
        })
    );
    if config.clients.is_empty() {
        println!("{}", i18::get_info(InfoType::CloudServerCliNoAccounts));
        return Ok(());
    }
    println!("{}", i18::get_info(InfoType::CloudServerCliAccountsHeader));
    for (key, quota) in &config.clients {
        println!(
            "{}",
            i18::get_info(InfoType::CloudServerCliAccount {
                name: account_name(&config, key),
                key: key.clone(),
                quota: human_size(*quota),
                used: human_size(account_used(&data_dir, key)),
            })
        );
    }
    Ok(())
}

fn key(args: &[String]) -> Result<(), String> {
    let count = match option(args, "count") {
        Some(value) => value
            .parse::<usize>()
            .map_err(|_| format!("invalid --count: {value}"))?,
        None => 1,
    };
    if count == 0 || count > 32 {
        return Err("--count must be between 1 and 32".into());
    }
    for _ in 0..count {
        println!(
            "{}",
            i18::get_info(InfoType::CloudServerCliKey {
                key: generate_key(),
            })
        );
    }
    Ok(())
}
