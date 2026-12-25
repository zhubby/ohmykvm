# OhMyKVM

基于 Radxa ZERO 3E、RA023 PoE HAT 和海备思 UHC07 的单机远程 KVM。参考 PiKVM 的视频与键鼠分层，
用 Rust 实现后端，用 React 和 TypeScript 实现浏览器控制台。ZERO 3W 仅保留为无线备选。

- [项目设计](docs/PROJECT_PLAN.md)涵盖接线、服务架构、协议、安全与开发阶段。
- [实机验收清单](docs/HARDWARE_BRINGUP.md)涵盖供电、视频采集、键鼠和并发测试。

## 软件优先路线

开发顺序固定为先完成软件，再进行真机测试。阶段 0 至 7 使用本机模拟器完成控制面、React
控制台、视频和 HID 代理抽象、故障注入、安全配置、部署与自动化回归。硬件尚未准备好
不会阻塞这些工作。只有模拟器发布门禁全部通过，才按[实机验收清单](docs/HARDWARE_BRINGUP.md)
执行 ZERO 3E、RA023 PoE HAT 和 UHC07 的 bring-up。真实硬件稳定性与 8 小时耐久测试放在最后。

**接线前注意**　ZERO 3E 的 PoE HAT 负责板卡供电，USB-C 1 同时承担 USB 2.0 OTG。
先只接 PoE 和 UHC07，验证 VBUS 隔断后再接目标机 USB。普通并联 Y 线可能造成 5 V 回灌。

当前应用包含本机模拟器及可构建的 Linux 采集、HID 与设备发现实现，尚无经过 Radxa 验收的刷写镜像。已在 Radxa ZERO 3 上跑通 Debian 12 ARM64 安装、Hagibis UVC 视频采集、动态预览和 USB 键鼠枚举。已验证两路 HID 清零报告，实际按键操作和端到端延迟仍待验收。

## 本机运行

准备稳定版 Rust、Node.js 22.12 以上版本和 npm。在仓库根目录执行以下命令。

```sh
npm --prefix web ci
npm --prefix web run build
OHMYKVM_DEV_MODE=1 OHMYKVM_SESSION_KEY=change-this-development-key cargo run --locked -p kvm-server
```

打开 <http://127.0.0.1:8787/>。Rust 服务同时提供构建后的 React 页面、API、WebSocket
和 MJPEG 视频。修改前端后需重新构建并刷新页面。可通过 `OHMYKVM_LISTEN=127.0.0.1:8888`
更换监听端口。按 Ctrl+C 停止服务。

## 文档

`docs/` 由 mdBook 管理，章节入口是 [`docs/SUMMARY.md`](docs/SUMMARY.md)。安装 mdBook 后可在仓库根目录预览或构建文档。

```sh
mdbook serve docs --open
mdbook build docs
```

构建结果写入 `target/mdbook`。文档构建也会在 GitHub Actions 中执行。

模拟器仅接受回环地址。本机模拟器需要显式设置 `OHMYKVM_DEV_MODE=1` 和至少 16 字节的 `OHMYKVM_SESSION_KEY`。
打开页面即可进入控制台，服务会为浏览器自动建立匿名会话。非回环监听要求启用 TLS，部署方式见[部署与运维](docs/DEPLOYMENT.md)。

## 试用控制台

1. 确认能看到 1920 × 1080 的测试图和递增的帧号。模拟源设定为每秒 30 帧，无人观看时暂停编码。
2. 页面在收到画面和设备状态后自动申请控制租约。看到**由你控制**后点击画面即可输入。按住按键或鼠标按钮，在模拟器状态中查看按下数量和 HID 报告总数。
   模拟器只把键鼠报告写入内存，画面不会随输入变化。心跳往返时间只反映控制通道的延迟。
   相对鼠标可用**锁定指针**连续移动。控制台会合并高频位移，在点击和按键前先发送待处理的位移，失焦时清空队列。
3. 用隐私窗口打开同一地址。两个会话可以同时观看，同一时间只有一个连接能控制。
   切换窗口、隐藏页面或进入设置时自动释放键鼠，回到控制台后自动接管。按 Esc 退出指针锁并暂停输入，点击画面恢复。
4. 刷新页面会复用匿名会话。切换浏览器或隐私窗口时会建立独立会话，同一时间仍只有一个连接能控制键鼠。

控制端每秒发送一次心跳。服务端按单调时钟独立检查，距上次有效心跳满 2.5 秒即开始释放。
重复序号和普通输入都不能延长心跳截止时间。连续 5 分钟无有效输入或控制满 1 小时也会释放，心跳不会延长这两个上限。服务端会先清空旧键鼠状态，再允许下一位控制者接管。

## 回归测试

完成依赖安装和前端构建后，在仓库根目录执行。浏览器测试会自行启动和停止监听
`127.0.0.1:18787` 的独立模拟器，以及 `127.0.0.1:18788` 的临时 SQLite 认证服务。

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
PLAYWRIGHT_CHANNEL=chrome npm --prefix web test
```

最后一条使用已安装的 Google Chrome。也可在 `web` 目录运行
`npx playwright install chromium --only-shell`，然后运行 `npm test`。

完整门禁可运行 `packaging/scripts/quality-gate.sh --soak-seconds 30`，包括真实 HTTPS 和临时目录部署演练。8 小时模拟耐久需单独运行并保留输出。

## 部署

`packaging/` 提供 systemd 单元、ConfigFS HID 模板和安装/升级/回滚脚本。在构建机上生成与板卡发行版匹配的 ARM64 `.deb`，板端只安装和运行。USB HID 和供电验证见实机验收清单。详见 [部署与运维](docs/DEPLOYMENT.md)。

```sh
DRY_RUN=1 RELEASE=target/release ROOT=/tmp/ohmykvm-stage VERSION=dev packaging/scripts/install.sh
DRY_RUN=1 RELEASE=target/release ROOT=/tmp/ohmykvm-stage VERSION=next packaging/scripts/upgrade.sh
# 真实 ConfigFS setup 只在阶段 8、确认 UDC 与 VBUS 隔离后执行
```

## 许可证

项目采用 [Apache-2.0](LICENSE)。第三方依赖保留各自授权，发布包附带原始授权文件及来源清单，
详见[第三方授权说明](docs/THIRD_PARTY.md)。视频模式可在画面右侧工具栏中调整，配置重启后生效。

## 设备模式

默认 `OHMYKVM_DEVICE_MODE=simulator`。显式使用 `hardware` 后，视频通过 `capture-agent`
的私有 Unix socket 读取，HID 可单独配置。未配置 HID 时提示键鼠未就绪，采集失效时清除旧画面。
硬件采集默认使用 MJPG 1920 × 1080、30 FPS。设备和网络支持时，可在两个服务共用的环境文件中将
`OHMYKVM_CAPTURE_FPS` 设为 `20` 或 `30`，缩短看到操作结果前的等待。
部署依赖、设备权限与启用步骤见[部署与运维](docs/DEPLOYMENT.md)，真机测试仍统一放在阶段 8。
