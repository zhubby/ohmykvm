# 软件部署与回滚

这些文件覆盖阶段 5 的软件部署与阶段 7 的打包检查。它们默认不启用服务，也不会在开发机上写入 `/sys`、GPIO 或 UDC。先构建 `target/release/kvm-server`、`hid-agent`、`capture-agent` 和 `web/dist`，生成第三方清单，再用 `RELEASE=target/release WEB_DIST=web/dist DRY_RUN=1 ROOT=/tmp/ohmykvm-stage packaging/scripts/install.sh` 检查安装路径。正式安装时 `RELEASE` 必须指向包含这三个程序的构建目录，`WEB_DIST` 指向前端构建产物，`VERSION` 用于保留可回滚的版本目录。

`ohmykvm.service` 以低权限用户运行控制面，`ohmykvm-hid.service` 才拥有建立 ConfigFS Gadget 所需的 root 权限。ConfigFS helper 在没有 UDC 时拒绝继续，尚未审查目标板的 VBUS 隔断、角色和报告描述符前不会猜测配置。HID helper 安装在 `/usr/lib/ohmykvm/configfs-hidg`，控制面通过 `/usr/lib/ohmykvm/current/kvm-server` 启动，静态页面通过 `OHMYKVM_WEB_DIST` 从同一 release 提供。

升级前先备份 `/etc/ohmykvm`，运行 `RELEASE=target/release DRY_RUN=1 ROOT=/tmp/ohmykvm-stage packaging/scripts/upgrade.sh` 检查动作。正式升级应先停止控制输入、保留只读管理面、验证 `/healthz` 和能力状态，再重启服务。失败时恢复备份并保持只读，禁止重放旧输入。`rollback.sh --dry-run` 会选择当前版本之外最近的 release 目录。

卸载脚本只移除安装文件，保留配置、审计和日志。Radxa 已验证 Debian 安装和 systemd 启动，ConfigFS 枚举与实机回滚仍待测试。

## 临时目录部署回归

构建后运行部署回归脚本。它会在独立临时根目录实际执行安装、升级、回滚和卸载，核对前端资源、版本链接、配置备份和卸载后保留的状态。测试用 `systemctl` 替身记录重启请求，不会调用开发机的 systemd。退出时自动清理临时目录。

```sh
cargo build --release --locked -p kvm-server -p kvm-agent --bins
npm --prefix web run build
python3 packaging/scripts/third-party-notices.py --output target/third-party-notices
packaging/scripts/test-deployment.sh
```

`packaging/scripts/quality-gate.sh --soak-seconds 30` 已包含这项真实临时目录演练。模拟耐久脚本持续消费 MJPEG 流并丢弃视频字节，检查进程存活和视频序号推进，不会把完整视频写入磁盘。短时运行只验证脚本和基本闭环，8 小时耐久仍需单独执行并保留原始输出。


## 匿名访问与 TLS

开发模式显式设置 `OHMYKVM_DEV_MODE=1`，只监听回环 HTTP，会话状态仅保存在内存。
持久模式不设置该变量，必须提供 `OHMYKVM_DATABASE` 和至少 16 字节的随机
`OHMYKVM_SESSION_KEY`。数据库父目录需要存在且服务用户可写，新数据库权限为 `0600`。
保持会话密钥稳定以便重启后验证 Cookie，控制租约和按键不会恢复。

首次启动保持 `OHMYKVM_LISTEN=127.0.0.1:8787`，通过本地浏览器或 SSH 本地转发打开页面即可使用。
服务会自动为每个浏览器建立匿名签名会话，控制权仍由独占租约仲裁。无需创建账号或设置密码。
如需远程访问，配置下列变量后启用 HTTPS。

```sh
OHMYKVM_TLS_CERT=/etc/ohmykvm/server.crt
OHMYKVM_TLS_KEY=/etc/ohmykvm/server.key
OHMYKVM_PUBLIC_ORIGIN=https://kvm.example.test:8787
```

三个变量需要同时设置。公开 Origin 只用于 Secure Cookie 和 TLS 配置，不再限制请求来源。它仍只包含 HTTPS 协议、主机和可选端口，不能带路径或末尾斜线。
证书应由客户端信任的 CA 签发，私钥仅允许服务用户读取。非回环监听要求 TLS，
TLS 模式禁止远程首次初始化。默认设备是模拟源，开放管理网访问不会启用真实视频或 HID。
生产环境还需按实际管理网络设置防火墙，不能使用开发示例密钥。

安装包提供 `/etc/ohmykvm/ohmykvm.env.example`，不会覆盖已有运行配置，也不会生成默认账号或凭据。
复制环境文件时设置 `0600` 并填写随机密钥。运行 systemd-sysusers 和 systemd-tmpfiles 后确认
状态目录归 `ohmykvm`，release 目录为 `0755` 以便低权限服务读取。
数据库访问在阻塞线程池执行，存储锁等待不会阻塞控制 watchdog。匿名会话创建失败会返回错误，
控制租约仍由独立 watchdog 负责释放。存储故障会返回失败，界面保留重试入口。

`packaging/scripts/test-tls.sh` 使用一次性证书和数据库实测证书验证、Secure Cookie 与 SIGTERM 退出。
脚本不会修改系统信任库。正式证书部署、真实 systemd 和 Linux 权限仍需在 Linux 环境核对。

## 持久配置与匿名会话

控制台只提供画面内的视频模式设置。会话有效期、视频写入超时、审计保留量和连接数属于服务配置，继续通过配置 API 或部署配置管理。
`GET /api/v1/configuration` 同时返回已保存配置和当前生效版本。
`PUT /api/v1/configuration` 使用提交的 `revision` 做并发检查，冲突返回 409。
配置保存后重启服务生效，当前会话保持原有到期时间。模拟视频固定为 MJPG 1280×720、10 FPS。
SQLite 自动从 schema v1 迁移到 v2，保留历史会话和审计数据以支持升级，旧用户表仅用于迁移兼容，
当前版本不提供账号 API 或用户管理界面。遇到未来版本会拒绝启动。
默认审计保留 10000 条，允许设置 100–100000 条，删除旧记录与新记录写入在同一事务内完成。

访问 `/api/v1/status` 或控制台页面时，服务会自动签发 HttpOnly 匿名会话 Cookie 和 CSRF Cookie。
匿名会话默认拥有控制和设备配置能力。服务接受任意 Host 和 Origin，请求源不做白名单限制。双提交 CSRF、连接数限制和控制租约仍然生效。
服务最多保留 256 个未过期会话，过期会话会自动清理，达到上限时新访问返回 `session_limit`。

视频为每位查看者保留有界队列，并通过独立发送任务和 TCP 写入超时处理背压。
慢查看者会释放连接名额，其他查看者和控制 watchdog 可以继续运行。
HTTP 与 HTTPS 停机均保留最长 5 秒的连接清理时间。

## 设备代理与授权文件

发布构建同时包含 `kvm-server`、`hid-agent` 和 `capture-agent`，安装前生成第三方清单。

```sh
cargo build --release --locked -p kvm-server -p kvm-agent --bins
python3 packaging/scripts/third-party-notices.py --output target/third-party-notices
NOTICES_DIR=target/third-party-notices RELEASE=target/release WEB_DIST=web/dist DRY_RUN=1 ROOT=/tmp/ohmykvm-stage packaging/scripts/install.sh
```

安装携带 Apache-2.0 的 `LICENSE`、`NOTICE` 和第三方授权清单。清单包含锁定依赖的原始授权文件，
记录来源和内容摘要。说明见 [第三方授权](THIRD_PARTY.md)。生成检查不构成法律兼容性结论。

`hid-agent` 有独立单调时钟租约检查、私有 Unix socket 和有界协议，Linux 设备打开使用非阻塞方式。
`capture-agent` 独立拥有 V4L2 子进程，通过有界 Unix socket 向控制面提供 MJPEG。
安装只放置服务模板和示例文件，不会启动代理、建立 Gadget 或切换硬件模式。
真实 Gadget 节点权限、UDC、采集及目标机枚举必须在阶段 8 验收。ConfigFS 描述符已经通过离线长度和键码范围测试。

## Linux 硬件模式准备

默认 `OHMYKVM_DEVICE_MODE=simulator`。显式改为 `hardware` 时还必须配置
`OHMYKVM_CAPTURE_SOCKET`，否则控制面拒绝启动。采集代理离线时保持真实设备的离线状态，
不会补入模拟图像。`OHMYKVM_HID_SOCKET` 可不配置，此时硬件模式仅用于查看，不能申请控制。
首次部署可只启用采集代理和控制面，HID 保持关闭。

在目标 Linux 发行版安装 `v4l-utils`，核对 `v4l2-ctl` 的绝对路径及该发行版提供的许可证和声明。
用 `v4l2-ctl --help-streaming` 确认支持 `--stream-to-hdr`。采集代理根据每个缓冲区的长度跳过损坏的 JPEG，持续无有效帧时超时重连。
该程序作为外部系统依赖使用，当前发布清单只收录随项目打包的 Rust 与生产 npm 依赖，
不涵盖发行版软件。采集代理直接执行配置的程序，清空子进程环境后仅设置 `LC_ALL=C`，不使用 shell 或 PATH 查找。

从 `/dev/v4l/by-id` 选择已确认的采集接口符号链接，核对其指向 `/dev` 内的字符设备。
环境文件中去掉以下变量的注释并替换设备标识。

```sh
OHMYKVM_DEVICE_MODE=hardware
OHMYKVM_CAPTURE_SOCKET=/run/ohmykvm-capture/video.sock
OHMYKVM_V4L2_CTL=/usr/bin/v4l2-ctl
OHMYKVM_CAPTURE_DEVICE=/dev/v4l/by-id/REPLACE_WITH_VERIFIED_DEVICE
OHMYKVM_CAPTURE_FPS=10
```

硬件模式使用数据库中保存的 `video_mode`，主服务与采集代理重启后会读取同一模式。
管理员页面会从 `v4l2-ctl -d <设备路径> --list-formats-ext` 发现并展示采集卡支持的 MJPG 和 YUYV 组合。
环境变量只作为数据库尚未建立时的回退默认值。
修改共享环境文件后执行 `systemctl restart ohmykvm-capture-agent.service ohmykvm.service`，
再用 `v4l2-ctl -d <设备路径> --get-parm` 和控制台核对模式。
高分辨率、YUYV 转换和高帧率会增加带宽与处理器负载。服务会校验模式并拒绝采集卡不支持的组合。
模拟器设置不受影响。

采集服务以 `ohmykvm` 用户、`video` 附加组运行，创建 `0700` 的 `/run/ohmykvm-capture`，
socket 权限为 `0600`。控制面使用相同服务账号访问 socket，不加入 `video` 或 `input` 组。
这提供进程与设备访问范围的隔离，同账号进程仍共享账号权限。
`DevicePolicy=closed` 默认不允许任何采集设备，管理员应在
`/etc/systemd/system/ohmykvm-capture-agent.service.d/device.conf` 中仅放行选定接口。

```ini
[Service]
DeviceAllow=/dev/v4l/by-id/REPLACE_WITH_VERIFIED_DEVICE rw
```

V4L2 配置需要读写设备。systemd 在服务启动时将路径解析为设备号，设备重插改变设备号后
需要重新核对并重启采集服务。禁止改为整个 `char-video4linux` 类的放行。
设备文件的账号权限也须允许 `ohmykvm` 访问。如果发行版默认权限不适用，可将下列规则作为
本机 udev 文件的模板，替换全部占位符并核对它只匹配一台设备、一个采集接口。

```udev
SUBSYSTEM=="video4linux", ATTRS{idVendor}=="REPLACE_VID", ATTRS{idProduct}=="REPLACE_PID", ATTRS{serial}=="REPLACE_SERIAL", ATTR{index}=="REPLACE_INDEX", GROUP="video", MODE="0660"
```

没有序列号时应使用经过确认的物理设备路径匹配，不能直接删除匹配条件形成宽泛规则。
此例只涉及视频接口，不授予主机键盘、鼠标或任意 `hidraw` 的访问权限。

硬件控制面的依赖可通过 `/etc/systemd/system/ohmykvm.service.d/capture.conf` 显式设置。

```ini
[Unit]
Wants=ohmykvm-capture-agent.service
After=ohmykvm-capture-agent.service
```

使用 `Wants` 可在采集服务停止时保留管理界面，视频接口在离线期间返回 503。

启用 HID 前按[实机验收清单](HARDWARE_BRINGUP.md)复核 VBUS 隔断、接线、UDC 和 VID/PID，
在 Debian 安装 `kmod` 和 `udev`。Gadget 服务通过 systemd 读取可选的
`/etc/ohmykvm/hid.conf`，文件应由 root 持有且权限为 `0600`。
为每块板子设置不同的序列号，示例如下。

```sh
OHMYKVM_HID_SERIAL=ohmykvm-board-001
OHMYKVM_HID_MANUFACTURER=OhMyKVM
OHMYKVM_HID_PRODUCT="OhMyKVM keyboard and mouse"
```

在 `ohmykvm.env` 设置 `OHMYKVM_HID_SOCKET=/run/ohmykvm-hid/control.sock`。
执行 `sudo systemctl enable --now ohmykvm-hid-agent.service` 会同时启动 Gadget 服务。
它会加载 `libcomposite` 和 `usb_f_hid`，绑定 UDC 并核对 ConfigFS 中两个功能的设备号。
只有键盘对应 `/dev/hidg0` 且鼠标对应 `/dev/hidg1` 时，才将这两个节点设为组
`ohmykvm` 可读写、权限 `0660`。若设备号不符，先排查其他 Gadget 的占用。
代理无需加入 `input` 组，设备白名单仅包含这两个节点。
确认目标机已经枚举两个接口后重启 `ohmykvm.service` 使 socket 配置生效。

发布内三个常驻服务和 Gadget setup 服务均设置 journal 每 30 秒最多 200 条日志。
该限制控制消息速率，不限制 journal 总大小。可在目标机依据现有日志策略，为
`/etc/systemd/journald.conf.d/ohmykvm-retention.conf` 配置如下容量上限。

```ini
[Journal]
SystemMaxUse=256M
RuntimeMaxUse=64M
```

这些 journald 设置作用于主机全部日志，安装包不会自动写入。目标机仍需验证 systemd
版本、设备 cgroup、udev 匹配和 Linux 文件权限。macOS 的临时目录回归只检查安装内容。

## 状态备份与恢复

`packaging/scripts/backup-state.py` 使用 Python 标准库的 SQLite backup API 创建一致性数据库快照。
安装后可执行 `/usr/lib/ohmykvm/current/backup-state.py`，需要 Python 3.9 或更新版本。
已提交的 WAL 数据会纳入快照，尚未提交的事务不会纳入。配置目录按文件复制，备份期间应保持
配置文件不变。备份目录包含配置与会话密钥等敏感内容，应保存到受控位置。目录权限为 `0700`，
文件权限为 `0600`，所有输入路径均拒绝符号链接和特殊文件。

先选择尚不存在的备份目录，然后执行以下命令。工具不会覆盖已有备份。

```sh
python3 packaging/scripts/backup-state.py backup \
  --database /var/lib/ohmykvm/ohmykvm.sqlite3 \
  --config-dir /etc/ohmykvm \
  --output /var/lib/ohmykvm/backup-before-upgrade \
  --timeout-seconds 5
```

备份清单记录格式版本、数据库 schema、文件长度和 SHA-256 摘要，不包含配置正文。
数据库快照通过 `PRAGMA integrity_check` 后才保留。SQLite 锁等待和备份复制受截止时间限制，
失败会清理本次创建的输出。文件系统自身的阻塞 I/O 不由 Python 截止时间中断。
摘要用于检测意外损坏。它没有独立签名，不能保证备份在不可信存储中的真实性。

恢复前先验证并写入新的数据库文件和配置目录。工具会检查完整清单、摘要与 SQLite 完整性，
拒绝未来格式、路径穿越、额外文件及已存在的目标。不会停止服务或覆盖运行中的状态。

```sh
python3 packaging/scripts/backup-state.py restore \
  --backup /var/lib/ohmykvm/backup-before-upgrade \
  --database /var/lib/ohmykvm/ohmykvm-restored.sqlite3 \
  --config-dir /etc/ohmykvm-restored \
  --timeout-seconds 5
```

验证恢复后的账号和配置后，停止控制服务，确认所有输入已释放，再将部署配置指向恢复的路径。
保留原数据库和配置以便回退，并核对恢复文件的服务用户归属。恢复的会话记录可能包含备份时
仍有效的 Cookie，正式切换时应轮换会话密钥以使旧会话失效，浏览器刷新页面后会自动建立新会话。

离线回归只使用临时目录，不会访问主机 `/etc` 或 `/var/lib/ohmykvm`。

```sh
python3 packaging/scripts/test-backup-state.py
```

## 软件归档与校验清单

安装包面向当前构建平台，跨平台发布需在对应平台重新构建二进制。Linux 采集依赖单独安装的
`v4l-utils`，归档不会把该系统工具打包，也不宣称已通过 Radxa 硬件验收。

```sh
cargo build --release --locked -p kvm-server -p kvm-agent --bins
npm --prefix web run build
python3 packaging/scripts/third-party-notices.py --offline --output target/third-party-notices
mkdir -p target/releases
python3 packaging/scripts/package-release.py --version development \
  --output target/releases/ohmykvm-development.tar.gz
```

输出路径必须尚不存在。归档含三个二进制、前端、安装与恢复脚本、部署模板、项目及第三方授权、
文档和锁文件。`MANIFEST.json` 记录每个文件的长度、权限、SHA-256、平台、源码提交及工作区是否有改动。
摘要用于发现损坏，没有签名。`source_dirty=true` 的归档不能据提交号推断源码完全一致。
相同输入字节和相同源码状态生成字节一致的归档，编译器产物本身的可重现性另行验证。
所有输入目录须由管理员控制并在打包期间保持不变。脚本拒绝显式输入根、仓库内目录组件及树内
符号链接和特殊文件。打包者负责确认三个二进制来自所记录提交，脚本不验证编译来源。

从可信源码取得校验脚本，在解压前检查归档路径、文件清单、权限、长度和摘要。

```sh
python3 packaging/scripts/verify-release.py target/releases/ohmykvm-development.tar.gz
```

该检查证明归档与随附清单一致，来源真实性仍需通过可信下载渠道或独立摘要确认。

解压到私有暂存目录，核对清单后，在解压目录执行安装脚本并显式指定二进制和前端位置。

```sh
RELEASE=bin WEB_DIST=web NOTICES_DIR=third-party-notices VERSION=development \
  packaging/scripts/install.sh
```

完整门禁同时从生成的归档解压并执行临时根目录安装、升级、回滚和卸载，避免只验证源码树。
GitHub Actions 为 Ubuntu 与 macOS 分别保留平台归档和校验输出，aarch64 设备代理另做交叉编译。
Linux ARM64 还执行原生完整门禁。长时模拟默认使用 Cargo 开发构建，验证归档内的优化二进制时
可使用 `--binary` 指定解压后的绝对路径。脚本复制并记录二进制摘要，打包者另行核对它与归档清单相符。

```sh
OHMYKVM_SOAK_LISTEN=127.0.0.1:18882 packaging/scripts/soak-simulator.sh \
  --seconds 28800 --binary /absolute/staging/ohmykvm/bin/kvm-server
```

## 只读存储故障演练

自动化测试在 SQLite 连接上启用 `PRAGMA query_only=ON`，确认持久写入返回管理错误，
已有匿名会话仍能读状态，持有按键的租约在原截止时间内释放。取消故障后可继续访问和保存配置。
事务回归检查失败操作没有留下部分配置和审计记录。这是数据库级只读注入，未实际挂载只读文件系统。

```sh
cargo test -p kvm-server --locked read_only_
```

## 运行状态与诊断

`/healthz` 是公开存活探针，报告软件版本、协议、配置 schema、设备模式和单调运行时长，
不等待会话、数据库或设备。`ok=true` 只说明 HTTP 服务存活，设备是否可用需访问状态和能力接口。

`/api/v1/status` 的 `diagnostics` 包含 watchdog 最近完成时间、两秒窗口的服务端观测帧率、
最新帧被观察后的时间、HID 最近请求应答耗时与最近设备故障。帧率由服务端序号增量测量，
既有 `video.fps` 仍表示模拟配置或协商模式，分别通过 `fps_source` 标识。
观测帧率不等于 HDMI 输入帧率、浏览器渲染帧率或端到端延迟。

硬件模式下，控制台向 `GET /video/stream.mjpeg` 发送
`Accept: image/jpeg, multipart/x-mixed-replace`，每次返回一张带 `X-Frame-Seq` 和
`Content-Length` 的最新 JPEG。收到 `X-Frame-Wait: 1` 后，浏览器解码完即携带
`X-After-Frame-Seq` 请求下一帧。服务端遇到相同帧号时最多等待 500 毫秒，慢速链路会跳过中间帧。
画面下方是浏览器解码的帧号，侧栏是服务端采集帧号。代理需保留上述请求头和响应头。
未优先请求 JPEG 的客户端和模拟器继续使用 MJPEG，`video.viewers` 只统计持续订阅的连接。
首帧超过 10 秒或后续超过 4 秒没有解码新帧时，控制台清除画面并自动重连。
若帧号持续增加且提示黑帧，请检查目标机是否休眠和 HDMI 输出状态。

Linux 内存来自 `/proc/self/status` 的当前 VmRSS，macOS 无此来源时明确返回 `null`。
USB 错误计数和跨进程采集时间尚无可靠来源，保持 `null`。
模拟模式的 `device.source=independent_fake_device_model` 标识独立故障测试模型，
其中计数不作为正在编码的视频或当前 Control 输入统计，运行统计使用 `video`、`hid` 和 `diagnostics`。

服务端向 stderr 输出固定字段的 JSON 启停、存储错误和采集状态变更事件，另保留 stdout 监听提示。
启动失败仅输出固定 `service_failed`，不输出原始错误字符串，排障先核对监听、数据库、TLS 和设备配置。
失败原因详细分类仍可后续扩充，禁止把 Cookie、令牌、密码和输入正文写入日志。

可选 GPIO 只有库接口，默认没有动作和网络入口。Linux GPIO v2 实现仅支持 aarch64 与 x86_64，
需要显式选择 `/dev/gpiochipN`、线号、极性及允许动作。异常会禁用适配器并仅重试撤销输出。
进程被强制终止、驱动卡住或掉电时，软件无法保证及时恢复物理电平，必须采用隔离电路与外部
上拉或下拉建立无源安全状态，接线及释放行为统一在阶段 8 单独验证。

## Debian 安装包

Radxa 上只安装和运行程序。Debian 12 ARM64 可用 Apple Silicon 上的 OrbStack 构建。
用 `orb create --arch arm64 debian:bookworm ohmykvm-bookworm` 创建虚拟机，已有同名虚拟机可复用。
在虚拟机里准备稳定版 Rust、GCC、libc6-dev 和源码，确认 `uname -m` 为 `aarch64`，
`getconf GNU_LIBC_VERSION` 为 `glibc 2.36`。在源码根目录执行第一条构建命令，
然后把三个 Linux 程序复制到打包机对应的 release 目录。可在 macOS 上完成其余步骤。
前端需先执行 `npm --prefix web ci`，首次生成授权清单若缺少依赖缓存，去掉 `--offline`。
打包机需使用与虚拟机一致的源码和锁文件。架构检查不能判断 glibc 兼容性，不要混用更新发行版的二进制。

```sh
cargo build --release --locked --target aarch64-unknown-linux-gnu -p kvm-server -p kvm-agent --bins
npm --prefix web run build
python3 packaging/scripts/third-party-notices.py --offline --output target/third-party-notices
python3 packaging/scripts/package-deb.py \
  --release target/aarch64-unknown-linux-gnu/release \
  --web-dist web/dist \
  --notices-dir target/third-party-notices \
  --version 0.1.0~dev.1 \
  --architecture arm64 \
  --depends 'systemd, python3 (>= 3.9), libc6 (>= 2.36), libgcc-s1' \
  --output target/releases/ohmykvm_0.1.0~dev.1_arm64.deb
```

包内包括 `kvm-server`、`hid-agent`、`capture-agent`、前端资源、systemd 单元、配置示例、Apache-2.0 授权和第三方清单。安装后默认仍是模拟器模式，不会自动启用服务。`systemd-sysusers` 和 `systemd-tmpfiles` 在安装时只处理本项目的账号和目录配置。硬件模式仍需管理员配置 V4L2 设备、`DeviceAllow` 和可选 HID socket，真实硬件验收保留到阶段 8。

先在 Debian 12 ARM64 虚拟机里试装，核对 `dpkg -V ohmykvm` 无输出。再将同一份包复制到板卡，
核对两端的 SHA-256，执行 `sudo apt install ./ohmykvm_0.1.0~dev.1_arm64.deb v4l-utils`。
按上文配置环境文件和设备白名单，执行 `sudo systemctl daemon-reload`，再执行
`sudo systemctl enable --now ohmykvm-capture-agent.service ohmykvm.service`。
在客户端运行 `ssh -N -L 127.0.0.1:18787:127.0.0.1:8787 radxa@板卡地址`，
打开 <http://127.0.0.1:18787/> 即可使用。升级前备份配置和状态，停止服务，安装新包后启动并核对版本。
使用 Debian 包管理器升级和卸载，避免与独立归档的安装脚本混用。

以下离线测试无需 Debian 主机。

```sh
python3 packaging/scripts/test-package-deb.py
```
