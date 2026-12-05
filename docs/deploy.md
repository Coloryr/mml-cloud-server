# 部署

服务端是一个无状态之外的普通 HTTP 服务：**只需要一个可执行文件 + 一个配置 + 一个数据目录**。
公网使用时在前面挂一层 HTTPS 反向代理即可。

| 方式 | 适合 | 入口 |
| --- | --- | --- |
| [Docker](#docker推荐) | 绝大多数情况、有 Docker 的机器 | `docker run` / `docker compose` |
| [二进制 + systemd](#linux二进制--systemd) | 不想用 Docker 的 Linux 服务器 | `docs/service/mml-cloud-server.service` |
| [Windows](#windows) | 家用 Windows 主机 | `start.ps1` / 计划任务 |
| [反向代理](#反向代理与-https) | 要给公网用 | Caddy / Nginx 示例 |

---

## Docker（推荐）

### 用现成镜像

```bash
docker run -d \
  --name mml-cloud-server \
  --restart unless-stopped \
  -p 48080:48080 \
  -v "$PWD/data:/data" \
  ghcr.io/coloryr/mml-cloud-server:latest
```

首次启动会生成 `data/cloud-server.json`（随机服务器密钥 + 一个客户端密钥），
并在日志里打印连接链接：

```bash
docker logs mml-cloud-server | grep mmlcloud
```

那串 `mmlcloud://connect?d=…` 就是启动器要粘贴的东西，**按密码对待**。

### 用 compose

```bash
docker compose up -d
docker compose logs -f          # 看链接
```

`docker-compose.yml` 已经配好端口、`./data` 卷和 `restart: unless-stopped`；
要改配额 / 对外地址，改 `data/cloud-server.json` 后 `docker compose restart`。

### 自己构建镜像

```bash
docker build -t mml-cloud-server .
docker run -d --name mml-cloud-server -p 48080:48080 -v "$PWD/data:/data" mml-cloud-server
```

镜像基于 `debian:bookworm-slim`，以 uid 10001 的非 root 用户运行，数据全在 `/data`。
arm64 机器直接用同一份 `Dockerfile` 构建（CI 会同时发布 amd64 / arm64）。

### 常用环境变量

| 变量 | 默认 | 说明 |
| --- | --- | --- |
| `MML_CONFIG` | `/data/cloud-server.json` | 配置文件路径 |
| `MML_LISTEN` | `0.0.0.0:48080` | **首次生成配置**时的监听地址 |
| `MML_QUOTA` | `2G` | 首次生成配置时第一个账户的配额 |
| `MML_PUBLIC_URL` | 空 | 对外地址，如 `https://cloud.example.com`；生成连接链接时用它 |

这些变量只在**配置不存在时**生效；已有配置以 `data/cloud-server.json` 为准。

### 容器里执行管理命令

```bash
docker exec mml-cloud-server mml-cloud-server account list --config /data/cloud-server.json
docker exec mml-cloud-server mml-cloud-server account add --config /data/cloud-server.json --name alice --quota 4G
docker exec mml-cloud-server mml-cloud-server link --config /data/cloud-server.json
```

服务是前台进程，容器里没有交互式控制台；需要的话 `docker attach mml-cloud-server`（`Ctrl-P Ctrl-Q` 脱离）。

---

## Linux（二进制 + systemd）

从 [Releases](https://github.com/Coloryr/mml-cloud-server/releases) 下载对应架构的压缩包，解压到 `/opt/mml-cloud-server`：

```bash
sudo useradd --system --home /var/lib/mml-cloud mml-cloud
sudo mkdir -p /var/lib/mml-cloud
sudo cp mml-cloud-server /opt/mml-cloud-server/mml-cloud-server
sudo chown -R mml-cloud:mml-cloud /opt/mml-cloud-server /var/lib/mml-cloud

# 首次生成配置
sudo -u mml-cloud /opt/mml-cloud-server/mml-cloud-server init \
  --config /var/lib/mml-cloud/cloud-server.json --listen 127.0.0.1:48080 --quota 2G
```

`docs/service/mml-cloud-server.service` 是现成的 systemd 单元：

```bash
sudo cp docs/service/mml-cloud-server.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now mml-cloud-server
sudo journalctl -u mml-cloud-server -n 50
```

---

## Windows

下载 zip 解压后，在解压目录里：

```powershell
.\start.ps1                          # 首次会 init 并打印连接链接
.\start.ps1 -Quota 4G -PublicUrl https://cloud.example.com
```

要开机自启，二选一：

- **计划任务**：新建任务，触发器"计算机启动时"，操作指向 `mml-cloud-server.exe`，参数
  `serve --config target/runtime/cloud-server.json`，起始于解压目录，勾选"不管用户是否登录都运行"
- **NSSM**：`nssm install mml-cloud-server` → 路径填 exe，参数 `serve --config target/runtime/cloud-server.json`

---

## 反向代理与 HTTPS

公网部署**必须**走 HTTPS：连接链接里带着服务器密钥与客户端密钥，明文传输等于泄露。

绑定 127.0.0.1 后由代理转发（Docker 则是把 `-p 127.0.0.1:48080:48080`）：

### Caddy（自动 HTTPS）

```caddyfile
cloud.example.com {
    reverse_proxy 127.0.0.1:48080
}
```

### Nginx

```nginx
server {
    listen 443 ssl http2;
    server_name cloud.example.com;

    ssl_certificate     /etc/letsencrypt/live/cloud.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/cloud.example.com/privkey.pem;

    # 上传配置 / 存档是整包 POST，默认 1m 会 413
    client_max_body_size 512m;
    proxy_read_timeout   300s;
    proxy_send_timeout   300s;

    location / {
        proxy_pass         http://127.0.0.1:48080;
        proxy_http_version 1.1;
        proxy_set_header   Host $host;
        proxy_set_header   X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header   X-Forwarded-Proto $scheme;
    }
}
```

配置好后把 `PublicUrl` 改成公网地址并**重新生成链接**：

```bash
# Docker
docker exec mml-cloud-server mml-cloud-server link --config /data/cloud-server.json
# 二进制
./mml-cloud-server link --config /var/lib/mml-cloud/cloud-server.json
```

旧链接不会自动失效（密钥没变），但里面的地址仍是旧的；把新链接发给用户即可。

---

## 配置说明

`cloud-server.json`（`init` 生成，普通 UTF-8 JSON，**不要带 BOM**）：

| 字段 | 说明 |
| --- | --- |
| `Listen` | 监听地址；只给本机用填 `127.0.0.1:48080`，容器内填 `0.0.0.0:48080` |
| `DataDir` | 数据根目录，**相对配置文件所在目录** |
| `ServerKey` | 所有客户端共用的服务器密钥，至少 16 字符 |
| `PublicUrl` | 对外地址；生成连接链接时用它 |
| `Clients` | 客户端密钥 → 配额字节数，一条就是一个账户 |
| `Names` | 客户端密钥 → 显示名 |

数据目录结构（与启动器实例根同布局）：

```text
data/accounts/<sha1(客户端密钥)>/<云端实例 UUID>/
  .minecraft/…       配置项
  mods/…             模组 / 资源包本体
  game.json  gui_setting.json  icon.png  modinfo.json
  config.json  mods.json  instance.json
  worlds/  backups/  存档与备份
```

---

## 备份与升级

- **备份**：服务端没有外部依赖，直接整份拷贝 `DataDir` 即可（`docker cp` / `rsync`）；
  停机拷贝最稳，运行中拷贝可能拿到写入一半的文件
- **升级容器**：`docker compose pull && docker compose up -d`，配置与数据格式向后兼容，
  老布局的数据会在启动时自动迁移
- **升级二进制**：替换可执行文件后 `systemctl restart mml-cloud-server`
- **换机器**：把 `DataDir` 和配置一起搬过去即可，客户端无需改动（地址不变的话）

---

## 安全清单

- [ ] 公网只暴露 443（反向代理），服务端口只监听 127.0.0.1
- [ ] 连接链接按密码对待，不要发到公开频道；泄露后删掉对应客户端密钥、加新的
- [ ] 每个使用者一个客户端密钥，配额按需分配
- [ ] 定期备份 `DataDir`，备份里同样含有用户数据
- [ ] `DataDir` 不要放在会被公开访问的 Web 目录下
