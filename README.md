# MML Cloud Server

M²L 启动器的**存档云同步服务端**。服务端与启动器分离维护，本仓库是独立实现。

- 协议：MML（启动器侧实现在 M²L 主仓的 `mml-cloud` 客户端里）
- 客户端连接：启动器「资源管理 → 存档 → 存档云同步」里粘贴本服务生成的链接
- 配额按客户端密钥分配，每个密钥就是一个独立账户
- 许可：AGPL-3.0（见 [LICENSE](LICENSE)）

## 快速开始

### Docker

```bash
docker run -d --name mml-cloud-server --restart unless-stopped \
  -p 48080:48080 -v "$PWD/data:/data" \
  ghcr.io/coloryr/mml-cloud-server:latest

docker logs mml-cloud-server | grep mmlcloud     # 首次启动打印的连接链接
```

或者 `docker compose up -d`（见 [docker-compose.yml](docker-compose.yml)）。

### 直接运行

```bash
cargo build --release
./target/release/mml-cloud-server init --config target/runtime/cloud-server.json --listen 0.0.0.0:48080 --quota 2G
./target/release/mml-cloud-server serve --config target/runtime/cloud-server.json
```

Windows 用 `./start.ps1`，bash 环境用 `./start.sh`：配置不存在时会先 `init` 再启动。

运行时数据（配置与账户数据）都在 `target/runtime/` 下，`target/` 不进版本库：

```text
target/runtime/cloud-server.json
target/runtime/data/accounts/…
```

**各种部署方式（Docker / systemd / Windows / 反向代理与 HTTPS）见 [docs/deploy.md](docs/deploy.md)。**

## 目录

| 路径 | 说明 |
| --- | --- |
| `src/` | 服务端本体（CLI、HTTP 接口、磁盘存储） |
| `src/cloud/` | 云同步协议、差异压缩包、网盘后端（从 M²L 主仓复制，Apache-2.0） |
| `src/log/` / `src/names/` / `src/testutil.rs` | 日志、命名与 i18n、测试临时目录（同上） |
| `tests/` | 协议端到端测试与各模块集成测试 |
| `docs/deploy.md` | 部署手册：Docker、systemd、Windows、反向代理 |
| `docs/service/` | systemd 单元 |
| `Dockerfile` / `docker-compose.yml` | 镜像与本地编排 |
| `.github/workflows/` | CI、镜像发布（GHCR）、多平台 Release |

## 管理命令

```bash
mml-cloud-server link --config target/runtime/cloud-server.json        # 列出连接链接
mml-cloud-server account list --config target/runtime/cloud-server.json
mml-cloud-server account add --config target/runtime/cloud-server.json --name alice --quota 4G
mml-cloud-server account quota --config target/runtime/cloud-server.json --key KEY --quota 8G
mml-cloud-server account remove --config target/runtime/cloud-server.json --key KEY
mml-cloud-server space --config target/runtime/cloud-server.json
```

`serve` 运行时也可以直接在控制台输入上述子命令（`help` 看列表，`stop` 关服）。

### 配置

`cloud-server.json`（首次 `init` 生成）：

```json
{
  "Listen": "0.0.0.0:48080",
  "DataDir": "data",
  "ServerKey": "…",
  "PublicUrl": "",
  "Clients": { "<client-key>": 2147483648 },
  "Names": { "<client-key>": "test" }
}
```

`DataDir` 相对配置文件所在目录（本地跑时就是 `target/runtime/data`）；每个账户的数据在 `data/accounts/<sha1(client-key)>/`，
每个云端实例一个目录，布局与本地实例根一致（`.minecraft/…`、`mods/…`、身份文件、清单）。

## 测试

```bash
cargo test
```

## 发布

- 打 `v*` 标签：CI 编译五个平台（linux x64/arm64、windows x64、macOS x64/arm64）并建 Release，
  同时构建 `linux/amd64` + `linux/arm64` 镜像推到 GHCR
- 镜像标签：`latest`（默认分支）、`x.y.z` / `x.y`（tag）、`sha-xxxx`（每次提交）

## 许可

服务端本体（`src/`、`tests/`、`Dockerfile`、工作流等）以 **GNU Affero General Public License v3.0**
发布，全文见 [LICENSE](LICENSE)。AGPL 要求：把本服务端作为网络服务对外提供时，
需要向使用者提供对应的完整源码。

`src/cloud`、`src/log`、`src/names`、`src/testutil.rs` 是从 M²L 主仓复制的 **Apache-2.0** 代码，
已并入本包，保持原许可不变（与 AGPL-3.0 兼容）。
