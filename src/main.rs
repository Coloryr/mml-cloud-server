//! 默认启动服务；`init` / `link` / `account` / `space` / `key` 见 `cli`。

mod cli;

use mml_cloud_server::names::{
    i18,
    i18_items::{
        error_type::{ErrorData, ErrorType},
        info_type::InfoType,
    },
};
use std::{path::PathBuf, process::ExitCode};

#[tokio::main]
async fn main() -> ExitCode {
    let _ = mml_cloud_server::names::get_lang_type();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str).unwrap_or("serve");
    let known = [
        "serve", "init", "link", "account", "space", "key", "help", "--help", "-h",
    ];
    // 不认识的第一个参数按旧用法当配置文件处理
    if command == "serve" || !known.contains(&command) {
        return match serve(&args).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!(
                    "{}",
                    i18::get_error(ErrorType::CloudServerFailed(ErrorData::from_error(error)))
                );
                ExitCode::FAILURE
            }
        };
    }
    match cli::run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!(
                "{}",
                i18::get_error(ErrorType::CloudServerCli(ErrorData::from_error(error)))
            );
            ExitCode::FAILURE
        }
    }
}

async fn serve(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let path = config_arg(args);
    let config = mml_cloud_server::read_config(&path)?;
    let listener = tokio::net::TcpListener::bind(&config.listen).await?;
    let server = std::sync::Arc::new(mml_cloud_server::Server::new(config, Some(path.clone()))?);
    let app = server.router.clone();
    eprintln!(
        "{}",
        i18::get_info(InfoType::CloudServerStart {
            address: listener.local_addr()?.to_string(),
        })
    );
    // 控制台管理命令与服务共用同一份配置，改完立即生效
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let console = server.clone();
    std::thread::spawn(move || cli::console(console, path, stop_tx));
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async move {
                    while stop_rx.changed().await.is_ok() {
                        if *stop_rx.borrow() {
                            return;
                        }
                    }
                    // 控制台线程结束不等于停服，保持等待 Ctrl+C
                    std::future::pending::<()>().await
                } => {}
            }
        })
        .await?;
    Ok(())
}

/// 取 `--config` 或第一个位置参数，默认当前目录的 cloud-server.json。
fn config_arg(args: &[String]) -> PathBuf {
    if let Some(value) = cli::option(args, "config") {
        return PathBuf::from(value);
    }
    let mut skip = false;
    for arg in args {
        if arg == "serve" {
            continue;
        }
        if skip {
            skip = false;
            continue;
        }
        if arg.starts_with("--") {
            if !arg.contains('=') {
                skip = true;
            }
            continue;
        }
        return PathBuf::from(arg);
    }
    PathBuf::from("cloud-server.json")
}
