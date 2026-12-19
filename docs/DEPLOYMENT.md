# 软件部署与回滚

这些文件是阶段 5 的可审查部署骨架。它们默认不启用服务，也不会在开发机上写入 `/sys`、GPIO 或 UDC。先构建 `target/release/kvm-server` 和 `web/dist`，再用 `RELEASE=target/release WEB_DIST=web/dist DRY_RUN=1 ROOT=/tmp/ohmykvm-stage packaging/scripts/install.sh` 检查安装路径。正式安装时 `RELEASE` 必须指向包含 `kvm-server` 的构建目录，`WEB_DIST` 指向前端构建产物，`VERSION` 用于保留可回滚的版本目录。

`ohmykvm.service` 以低权限用户运行控制面，`ohmykvm-hid.service` 才拥有建立 ConfigFS Gadget 所需的 root 权限。ConfigFS helper 在没有 UDC 时拒绝继续，尚未审查目标板的 VBUS 隔断、角色和报告描述符前不会猜测配置。HID helper 安装在 `/usr/lib/ohmykvm/configfs-hidg`，控制面通过 `/usr/lib/ohmykvm/current/kvm-server` 启动，静态页面通过 `OHMYKVM_WEB_DIST` 从同一 release 提供。

升级前先备份 `/etc/ohmykvm`，运行 `RELEASE=target/release DRY_RUN=1 ROOT=/tmp/ohmykvm-stage packaging/scripts/upgrade.sh` 检查动作。正式升级应先停止控制输入、保留只读管理面、验证 `/healthz` 和能力状态，再重启服务。失败时恢复备份并保持只读，禁止重放旧输入。`rollback.sh --dry-run` 会选择当前版本之外最近的 release 目录。

卸载脚本只移除安装文件，保留配置、审计和日志。真实 Radxa 安装、systemd 启动、ConfigFS 枚举和回滚仍属于阶段 8 前的部署模拟验证，当前没有真机结论。

## 临时目录部署回归

构建后运行部署回归脚本。它会在独立临时根目录实际执行安装、升级、回滚和卸载，核对前端资源、版本链接、配置备份和卸载后保留的状态。测试用 `systemctl` 替身记录重启请求，不会调用开发机的 systemd。退出时自动清理临时目录。

```sh
cargo build --release --locked -p kvm-server
npm --prefix web run build
packaging/scripts/test-deployment.sh
```

`packaging/scripts/quality-gate.sh --soak-seconds 30` 已包含这项真实临时目录演练。模拟耐久脚本持续消费 MJPEG 流并丢弃视频字节，检查进程存活和视频序号推进，不会把完整视频写入磁盘。短时运行只验证脚本和基本闭环，8 小时耐久仍需单独执行并保留原始输出。


## 管理员初始化与 TLS

开发模式显式设置 `OHMYKVM_DEV_MODE=1`，只监听回环 HTTP，认证状态仅保存在内存。
持久模式不设置该变量，必须提供 `OHMYKVM_DATABASE` 和至少 16 字节的随机
`OHMYKVM_SESSION_KEY`。数据库父目录需要存在且服务用户可写，新数据库权限为 `0600`。
保持会话密钥稳定以便重启后验证 Cookie，控制租约和按键不会恢复。

首次启动保持 `OHMYKVM_LISTEN=127.0.0.1:8787`，通过本地浏览器或 SSH 本地转发打开页面，
创建管理员。账号允许英文字母、数字、下划线、点和短横线，最多 64 字节，密码为
12–1024 字节。没有默认密码。初始化完成后停止服务，配置下列变量再启用 HTTPS。

```sh
OHMYKVM_TLS_CERT=/etc/ohmykvm/server.crt
OHMYKVM_TLS_KEY=/etc/ohmykvm/server.key
OHMYKVM_PUBLIC_ORIGIN=https://kvm.example.test:8787
```

三个变量需要同时设置。公开 Origin 只包含 HTTPS 协议、主机和可选端口，不能带路径或末尾斜线。
证书应由客户端信任的 CA 签发，私钥仅允许服务用户读取。非回环监听同时要求密码认证与 TLS，
TLS 模式禁止远程首次初始化。当前设备仍是模拟源，开放管理网访问不会启用真实视频或 HID。
生产环境还需按实际管理网络设置防火墙，不能使用开发示例密钥。

安装包提供 `/etc/ohmykvm/ohmykvm.env.example`，不会覆盖已有运行配置，也不会生成默认凭据。
复制环境文件时设置 `0600` 并填写随机密钥。运行 systemd-sysusers 和 systemd-tmpfiles 后确认
状态目录归 `ohmykvm`，release 目录为 `0755` 以便低权限服务读取。
数据库访问在阻塞线程池执行，存储锁等待不会阻塞控制 watchdog。注销先撤销输入，再保存
安全撤销与审计。存储故障会返回失败，界面保留重试入口，不会声称注销完成。

`packaging/scripts/test-tls.sh` 使用一次性证书和数据库实测证书验证、Secure Cookie 与 SIGTERM 退出。
脚本不会修改系统信任库。正式证书部署、真实 systemd 和 Linux 权限仍需在 Linux 环境核对。

## 持久配置与账号管理

管理员可通过控制台的管理入口配置会话有效期、视频写入超时、审计保留量和连接数。
`GET /api/v1/configuration` 同时返回已保存配置和当前生效版本。
`PUT /api/v1/configuration` 使用提交的 `revision` 做并发检查，冲突返回 409。
配置保存后重启服务生效，当前会话保持原有到期时间。模拟视频固定为 MJPG 1280×720、10 FPS。
SQLite 自动从 schema v1 迁移到 v2，保留用户、会话和审计，遇到未来版本会拒绝启动。
默认审计保留 10000 条，允许设置 100–100000 条，删除旧记录与新记录写入在同一事务内完成。

`/api/v1/users` 支持管理员创建和列出账号，`/api/v1/users/{id}` 支持更改角色、密码和删除。
最多保留 256 个账号，禁止删除或降级最后一个管理员。账号变更撤销该用户的既有会话，
同时终止关联的视频和控制连接。旧版没有用户归属的会话会一并撤销，避免保留无法确定归属的权限。
管理员操作不会返回密码哈希，也不会把密码写入审计或浏览器存储。

视频为每位查看者保留有界队列，并通过独立发送任务和 TCP 写入超时处理背压。
慢查看者会释放连接名额，其他查看者和控制 watchdog 可以继续运行。
HTTP 与 HTTPS 停机均保留最长 5 秒的连接清理时间。

## HID 代理与授权文件

发布构建现需同时构建 `kvm-server` 和 `hid-agent`，安装前生成第三方清单。

```sh
cargo build --release --locked -p kvm-server -p kvm-agent --bins
python3 packaging/scripts/third-party-notices.py --output target/third-party-notices
NOTICES_DIR=target/third-party-notices RELEASE=target/release WEB_DIST=web/dist DRY_RUN=1 ROOT=/tmp/ohmykvm-stage packaging/scripts/install.sh
```

安装携带 Apache-2.0 的 `LICENSE`、`NOTICE` 和第三方授权清单。清单包含锁定依赖的原始授权文件，
记录来源和内容摘要。说明见 [第三方授权](THIRD_PARTY.md)。生成检查不构成法律兼容性结论。

`hid-agent` 有独立单调时钟租约检查、私有 Unix socket 和有界协议，Linux 设备打开使用非阻塞方式。
服务模板尚不自动启用。当前控制面仍使用内存 HID，代理接入仍在开发。
真实 Gadget 节点权限、UDC 和目标机枚举必须在阶段 8 验收。ConfigFS 描述符已经通过离线长度和键码范围测试。
