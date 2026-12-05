#!/bin/sh
# 容器入口：没有配置就先 init，然后前台跑 serve。
#
# 传了参数时直接执行（例如 `docker run --rm -v ./data:/data mml-cloud-server account list`）。
# 环境变量：MML_CONFIG / MML_LISTEN / MML_QUOTA / MML_PUBLIC_URL
set -eu

BIN=/usr/local/bin/mml-cloud-server
CONFIG="${MML_CONFIG:-/data/cloud-server.json}"
LISTEN="${MML_LISTEN:-0.0.0.0:48080}"
QUOTA="${MML_QUOTA:-2G}"

if [ "$#" -gt 0 ]; then
  exec "$BIN" "$@"
fi

if [ ! -f "$CONFIG" ]; then
  echo "config not found, creating $CONFIG"
  mkdir -p "$(dirname "$CONFIG")"
  set -- init --config "$CONFIG" --listen "$LISTEN" --quota "$QUOTA"
  if [ -n "${MML_PUBLIC_URL:-}" ]; then
    set -- "$@" --public-url "$MML_PUBLIC_URL"
  fi
  "$BIN" "$@"
  # init 打印的连接链接就是客户端要粘贴的那串，别让它滚出日志
  echo "keep the link above: it is what the launcher needs"
fi

exec "$BIN" serve --config "$CONFIG"
