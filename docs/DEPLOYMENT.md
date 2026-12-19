# 软件部署与回滚

这些文件是阶段 5 的可审查部署骨架。它们默认不启用服务，也不会在开发机上写入 `/sys`、GPIO 或 UDC。先构建 `target/release/kvm-server`，再用 `RELEASE=target/release DRY_RUN=1 ROOT=/tmp/ohmykvm-stage packaging/scripts/install.sh` 检查安装路径。正式安装时 `RELEASE` 必须指向包含 `kvm-server` 的构建目录，`VERSION` 用于保留可回滚的版本目录。

`ohmykvm.service` 以低权限用户运行控制面，`ohmykvm-hid.service` 才拥有建立 ConfigFS Gadget 所需的 root 权限。ConfigFS helper 在没有 UDC 时拒绝继续，尚未审查目标板的 VBUS 隔断、角色和报告描述符前不会猜测配置。HID helper 安装在 `/usr/lib/ohmykvm/configfs-hid`，控制面通过 `/usr/lib/ohmykvm/current/kvm-server` 启动。

升级前先备份 `/etc/ohmykvm`，运行 `RELEASE=target/release DRY_RUN=1 ROOT=/tmp/ohmykvm-stage packaging/scripts/upgrade.sh` 检查动作。正式升级应先停止控制输入、保留只读管理面、验证 `/healthz` 和能力状态，再重启服务。失败时恢复备份并保持只读，禁止重放旧输入。`rollback.sh --dry-run` 会选择当前版本之外最近的 release 目录。

卸载脚本只移除安装文件，保留配置、审计和日志。真实 Radxa 安装、systemd 启动、ConfigFS 枚举和回滚仍属于阶段 8 前的部署模拟验证，当前没有真机结论。
