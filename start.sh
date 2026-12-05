#!/usr/bin/env bash
# 启动 M²L 存档云同步服务器；首次运行会生成配置并打印连接链接。
# 配置默认放在脚本同目录的 cloud-server.json。
#
# 可用环境变量：
#   MML_CLOUD_CONFIG      配置文件名或绝对路径
#   MML_CLOUD_LISTEN      首次生成配置时的监听地址
#   MML_CLOUD_QUOTA       首次生成配置时的默认配额
#   MML_CLOUD_PUBLIC_URL  对外访问地址
#   MML_CLOUD_RELEASE     置 1 时用 release profile
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# 独立仓库：脚本就在项目根，cargo 直接在这里跑
repo="$here"
config="${MML_CLOUD_CONFIG:-target/runtime/cloud-server.json}"
case "$config" in
  /*) ;;
  *) config="$here/$config" ;;
esac
listen="${MML_CLOUD_LISTEN:-127.0.0.1:48080}"
quota="${MML_CLOUD_QUOTA:-1G}"
public_url="${MML_CLOUD_PUBLIC_URL:-}"

cargo_args=(run -p mml-cloud-server)
if [[ "${MML_CLOUD_RELEASE:-0}" == "1" ]]; then
  cargo_args+=(--release)
fi

cd "$repo"
# 运行时数据统一放 target/runtime，首次运行要先把目录建出来
mkdir -p "$(dirname "$config")"
created=0
if [[ ! -f "$config" ]]; then
  echo "Config not found; creating $config"
  init_args=("${cargo_args[@]}" -- init --config "$config" --listen "$listen" --quota "$quota")
  if [[ -n "$public_url" ]]; then
    init_args+=(--public-url "$public_url")
  fi
  cargo "${init_args[@]}"
  created=1
fi

# init 已经打印过链接，只有复用已有配置时才再列一遍
if [[ "$created" -eq 0 ]]; then
  cargo "${cargo_args[@]}" -- link --config "$config"
fi
exec cargo "${cargo_args[@]}" -- serve --config "$config"