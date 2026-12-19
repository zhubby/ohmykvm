# ohmykvm 项目设计计划

## 1. 项目目标

ohmykvm 是一个单机远程 KVM。主方案采用 Radxa ZERO 3E 和专用 RA023 PoE HAT，
一根网线提供千兆以太网连接和电力。海备思 UHC07 采集目标机的 HDMI 画面，
ZERO 3E 通过 USB HID Gadget 发送浏览器的键鼠输入。ZERO 3W 作为无线备选。
以下为设计目标。本地模拟工作台使用生成的测试画面和内存中的 HID 报告，
实机功能与性能以[验收记录](HARDWARE_BRINGUP.md)为准。

第一版的目标是稳定支持一台目标机器，局域网内可用，优先完成以下能力。

- 通过 Linux V4L2 采集 UHC07 视频，优先验证标准 UVC 驱动
- 在浏览器显示 MJPEG 视频流
- 通过 USB HID Gadget 注入键盘和鼠标
- 单一控制会话和只读查看会话
- 断线、超时和服务重启时释放所有按键和鼠标按钮
- 提供设备能力、健康状态、日志和基础审计
- 以 systemd 服务和安装脚本部署到 Radxa

以下内容放到后续版本。

- H.264 或 WebRTC 低带宽视频
- 音频回传
- 虚拟存储和 ISO 挂载
- 多目标机器切换
- 复杂的 ATX 控制板和远程电源管理

## 2. 已知硬件与必须确认的事实

主方案按 ZERO 3E V1.2 设计，其他修订版接线前需核对相应原理图。

| 项目 | 设计依据 |
| --- | --- |
| SoC | Rockchip RK3566，四核 Cortex-A55，最高 1.6 GHz |
| 内存 | 1、2、4 或 8 GB LPDDR4，实际取决于 SKU |
| 主机 USB | USB 3.0 Type-C Host 一个 |
| OTG USB | USB 2.0 Type-C OTG 一个，可用于 USB Gadget，角色和供电需实测 |
| 网络 | 板载千兆以太网，首轮通过 DHCP 获取管理地址 |
| 存储 | microSD，无板载 eMMC。建议高耐久卡，限制日志大小和写入频率 |
| 显示输出 | Micro HDMI，最高 1080p60 输出。该接口不是视频采集输入 |
| 摄像头接口 | 22 针、0.5 mm 间距的 4 lane MIPI CSI |
| 供电 | 另配 RA023 PoE HAT 和支持 IEEE 802.3af、Mode A 的千兆 PoE 交换机，实测整机功耗及 USB 负载余量 |
| 尺寸 | 约 65 mm x 30 mm |

[海备思 UHC07 产品页](https://www.hagibis.com/products/video-capture-card-222)确认型号和
USB-C / USB-A 两种接法。两种接头共用一条采集链路。产品图显示 HDMI 输入，接入
ZERO 3E 时优先用 USB-C 直连 Host 口。接口外形无法确定 USB 速率或 Linux 驱动支持情况。

首轮按[实机验收清单](HARDWARE_BRINGUP.md)分开验证以下几项。

1. **HDMI 输入**。在目标机核对 EDID、实际输出时序、开机自检画面和模式切换，记录 HDCP 限制。
2. **USB 采集**。在 Radxa 核对 VID/PID、协商速率、驱动和 V4L2 节点。记录支持的格式与实测帧率，单独枚举 ALSA 录音端点。
3. **浏览器显示**。记录实际送出的 JPEG 尺寸、帧率、带宽和端到端延迟。HDMI 输入时序、USB 输出和浏览器显示可以各不相同。
4. **供电与 HID**。验证目标机关机时 Radxa 保持在线，目标机重新开机时键鼠可用，同时运行采集和网络负载。

## 3. 硬件连接方案

### 3.1 MVP 连接

```text
管理电脑浏览器 ◄── 局域网 ──► PoE 交换机 ◄── 网线 ──► ZERO 3E RJ45 + RA023
目标机 HDMI OUT ──► UHC07 HDMI IN ── USB-C ──► ZERO 3E USB 3 Host
目标机 USB Host ◄── HID 数据 ── VBUS 隔断器 ── ZERO 3E USB-C 1（OTG）
```

**先仅用 PoE 供电，暂不接目标机 USB**。按[官方安装说明](https://docs.radxa.com/zero/zero3/accessories/3e-poe-hat)
装好并拧紧参与导电的铜柱和螺丝。HAT 螺丝端子标为 12 V 输出，禁止接至主板或 USB 的
5 V 电源线。交换机端口的额定功率不能直接折算为板端可用电流，需带 UHC07 实测。

[ZERO 3E V1.2 原理图第 18、19 页](https://dl.radxa.com/zero3/docs/hw/3e/radxa_zero_3e_v1200_schematic.pdf#page=18)
显示 USB-C 1 的 VBUS 与 40 针排针的 2、4 脚共用 `+5V_INPUT`。普通 USB 线直连
目标机会让两路 5 V 相连，存在回灌风险。采用经验证能双向隔断 VBUS、保留 D+/D−、
地线与正确 Type-C 角色识别的装置。板载 `USB_OTG0_VBUSDET` 由 `VCC_SYS` 分压，
应结合 UDC 状态和目标机实际枚举判断连接情况。

若板载 Gadget 无法安全地与供电共存，保持 PoE 供电，断开目标机与 USB-C 1，评估独立 USB HID
微控制器经隔离串口连接 Radxa，由目标机 USB 供电。替换 `hid-agent` 的设备实现，
沿用控制租约、输入事件与释放协议。此方案需要额外硬件，参考
[PiKVM Pico HID](https://docs.pikvm.org/pico_hid/) 的设备分工，另行验证电平和固件兼容性。

**无线备选**。ZERO 3W 使用板载 Wi-Fi，USB-C 1 接独立 5 V/3 A 电源。启用 OTG 前需
单独核实该板型的电源与数据分离方案。两种板型均可在采集卡供电不足时评估不向上游
回灌的有源 Hub，随后重测稳定性。

### 3.2 电源控制的安全边界

MVP 可以只实现浏览器显示和键鼠。需要电源按钮、复位按钮或硬断电时，使用带
隔离的继电器或开漏输出电路，并让 GPIO 只驱动隔离器件。不得把主板前面板针脚
直接连接到 Radxa GPIO，也不得把 ATX 电源电压引入 GPIO。

电源控制应通过单独的 `power-agent` 完成。它需要对脉冲时长、最小间隔和极性做
配置校验，并在每次动作中写入审计日志。

## 4. 总体软件架构

软件采用控制面、视频面和设备代理分离的结构。Rust 是后端和设备代理的主要
实现语言，React 和 TypeScript 用于浏览器界面。

```text
React 控制台
  │ HTTPS（页面、REST、MJPEG）与 WSS（输入、状态）
  ▼
kvm-server（各代理通过独立的本机 Unix socket 通信）
  ├── capture-agent ◄── V4L2 ◄── UHC07
  ├── hid-agent ──► USB HID ──► 目标机
  ├── device-agent ── 设备发现和健康检查
  └── power-agent ── 隔离开关（可选）
```

### 4.1 `kvm-server`

建议使用 Rust、Tokio、Axum、Serde 和 tracing，通过 SQLx 访问 SQLite。持久化用户和审计
记录，控制租约与按键状态仅存于内存。服务重启后必须重新取得控制权。主要职责如下。

- HTTPS、静态文件和 API
- 用户认证、密码哈希、会话和角色
- 单一控制租约。查看者可以并存，控制者同一时间只能有一个
- WebSocket 输入协议和输入状态机
- 调用设备代理并把设备能力转换为稳定的 API
- 健康检查、指标、审计和配置
- 对浏览器断线、租约过期和代理错误执行 `release_all`

只有 `capture-agent` 打开采集节点。`kvm-server` 将收到的完整 JPEG 帧通过独立的
HTTPS 端点分发，输入 WebSocket 只承载控制事件与状态。

### 4.2 `capture-agent`

`capture-agent` 以低权限用户运行，使用 V4L2 打开 UHC07。首版优先选择采集棒
已经输出的 MJPEG 格式，避免在 RK3566 上做无必要的解码和重新编码。它负责
以下内容。

- 枚举设备和能力
- 选择经过配置且设备支持的格式、分辨率和帧率
- 启动、停止和重启采集
- 丢帧计数、当前帧率、设备断开状态和最后一帧时间
- 通过内部接口把帧交给 `kvm-server` 的独立视频端点

同一台采集卡只开一路采集。对能独立解码的 `MJPG` 帧直接封装
`multipart/x-mixed-replace`。每位查看者仅保留一帧待发送的新画面，写入超时即断开，
避免慢客户端阻塞采集和键鼠。服务端禁止缓存视频，代理层关闭响应缓冲。

如果 UHC07 只提供 YUYV，先验证 USB 带宽，再实测低分辨率下 JPEG 编码的 CPU 和延迟。
若没有可读的 V4L2 采集节点，暂停该卡的直通方案，继续模拟设备联调。

### 4.3 `hid-agent`

由一次性特权 systemd 单元通过 ConfigFS 建立 Boot 键盘和相对鼠标功能并绑定 UDC。
`hid-agent` 以普通用户运行，仅获准访问对应的 `/dev/hidg*` 节点。报告描述符固定版本化，
键盘与鼠标分别测试。

它必须实现以下安全状态。

- 每个按键按下都对应一次释放
- 鼠标按钮断线时全部释放
- 收到当前租约的 `release_all` 时丢弃待处理输入，对键盘和鼠标分别写入全释放报告
- 拒绝过期租约、重复序号和超出范围的鼠标移动
- 控制进程退出或续约超时时独立触发释放，重启后先清零再开放输入
- USB 未枚举或写入失败时丢弃队列，标记输入不可用。重新枚举后先写入全释放报告，禁止重放旧事件

ConfigFS 初始化和 systemd 权限设置属于部署文件，不由浏览器接口动态修改。

### 4.4 `power-agent`

这是可选代理。它只允许配置中声明的动作，例如短按电源、长按电源和复位。
代理不提供任意 GPIO 写入接口。每个动作都需检查角色、动作间隔和审计记录。

### 4.5 `device-agent` 与 watchdog

设备代理负责发现 UVC、HID、网络和 GPIO 的存在状态。watchdog 负责发现采集
线程卡死、HID 代理无响应、网络中断和过高温度。恢复动作按轻到重执行。

1. 重启采集流
2. 重启对应代理
3. 保留控制面并报告降级状态
4. 只有显式配置时才重启整机

## 5. 浏览器前端设计

前端使用 React、TypeScript、Vite、React Router 和一个轻量状态管理方案。

首版页面包括以下内容。

- 登录页
- KVM 工作台。左侧为视频，右侧为连接、延迟、输入和电源状态
- 只读查看模式
- 设置页。视频模式、会话超时、用户和网络设置
- 设备诊断页。UHC07 能力、HID 枚举状态、温度、日志和版本

视频首版使用独立的 `GET /video/stream.mjpeg`，React 用 `<img>` 显示。这样
可以让输入 WebSocket 保持低延迟，也避免浏览器端引入复杂媒体栈。后续切换到
WebRTC 时，保留同一个视频能力 API 和工作台接口。

工作台默认只读。用户取得控制权且画面获得焦点后，前端才捕获输入。用
`KeyboardEvent.code` 映射物理键位，过滤自动重复。相对鼠标使用 Pointer Lock，提供显式退出按钮。
失焦、页面隐藏、退出指针锁或离开页面时，停止续约，清空浏览器按键状态，连接仍可写时
尽力发送 `release_all` 并归还租约。断网后由服务端和设备代理负责释放。重连默认只读。

## 6. API 与协议草案

### 6.1 REST API

| 方法 | 路径 | 用途 |
| --- | --- | --- |
| `POST` | `/api/v1/auth/login` | 创建会话 |
| `POST` | `/api/v1/auth/logout` | 注销会话并释放输入 |
| `GET` | `/api/v1/me` | 当前用户和角色 |
| `GET` | `/api/v1/capabilities` | UVC、视频、HID、电源的实际能力 |
| `GET` | `/api/v1/status` | 设备状态、指标摘要和降级状态 |
| `POST` | `/api/v1/control/lease` | 为当前会话的指定 WebSocket 连接请求独占租约 |
| `DELETE` | `/api/v1/control/lease` | 携带当前租约 ID 归还控制权 |
| `POST` | `/api/v1/power/{action}` | 可选扩展，首版不注册此路由 |
| `GET` | `/video/stream.mjpeg` | 视频流 |
| `GET` | `/api/v1/audit` | 管理员读取审计事件 |

REST 失败响应包含可机器读取的错误码。能力接口分别报告驱动枚举的模式、通过测试的
模式及音频端点状态。状态接口报告当前协商模式、实际帧率、最后一帧时间与 HID 枚举状态。
未检测的字段标为未知。区分采集卡离线、帧超时和已知无信号，不能仅凭黑屏推断 HDCP。

### 6.2 WebSocket 输入消息

端点为 `/api/v1/control/ws`。每条客户端消息都带有 `version`、`type`、`seq`、
`sent_at`、`request_id` 和 `lease_id`。同一租约内 `seq` 严格递增。`sent_at` 只用于诊断，
服务端和代理使用板端单调时钟判断超时，避免浏览器与板端时钟不同步导致误判。

首版消息类型包括以下内容。

```json
{"version":1,"type":"key_down","seq":41,"sent_at":1730000000000,
 "request_id":"r-41","lease_id":"lease-1","payload":{"usage":4}}
```

- `key_down` 和 `key_up` 使用 USB HID usage code
- `mouse_move` 使用有界的相对位移
- `mouse_button` 使用左键、右键和中键
- `mouse_wheel` 使用有界的垂直滚动量，水平滚动按描述符能力启用
- `release_all` 清空服务端和 HID 代理状态
- `ping` 和 `pong` 用于测量延迟和检测断线

服务端推送租约、设备和视频状态。仅在代理成功写入本次输入对应的全部 HID 报告后，
返回带原 `request_id` 和 `seq` 的 `input_ack`。写入失败返回 `input_error`，禁止自动重放。

### 6.3 控制权交接与断线释放

1. **申请**。经认证的 WebSocket 建立后，服务端下发 `connection_id`。租约绑定用户会话、
   连接和本次新生成的 `lease_id`。已有控制者时返回 HTTP 409。查看者无权申请。
2. **续约**。前端每秒发送一次应用层 `ping`。服务端只在当前租约通过校验后向代理同步
   同一单调时钟截止时间。心跳仅维持连接，不能延长用户空闲上限或租约总时长。
3. **失联**。显式断开、主动归还、注销或撤权立即撤销租约。无通知断网时，距最后一次
   有效续约满 2.5 秒开始释放，预留 0.5 秒写入时间。代理独立检查截止时间，控制进程
   失联时无需等待服务恢复。USB 可写时目标为最后一次有效续约后 3 秒内完成释放。
4. **交接**。先拒绝旧租约的新消息，清空排队事件，再等代理确认两份全释放报告已写入。
   确认前不授予新租约。过期的输入、释放、断开回调及迟到的确认都不能影响新租约。
   写入失败时转为只读，直到代理恢复并确认清零。

## 7. 认证、授权与网络安全

- 首次启动必须通过本地初始化流程设置管理员密码，禁止内置默认密码
- 密码使用 Argon2id 保存，Cookie 使用 HttpOnly、Secure 和合适的 SameSite 属性
- 修改状态的 HTTP 请求校验来源和 CSRF 令牌。WebSocket 握手校验 Origin 与会话，输入逐条校验角色、租约和序号
- MJPEG、状态和控制端点共用会话授权。注销、会话过期或撤权时取消关联的在途视频响应和 WebSocket，释放输入并清除页面上的旧画面
- 管理员、控制者和查看者分离权限
- 控制租约设置最大时长和空闲超时，续租需要持续心跳
- API 和 WebSocket 做连接数、消息速率和登录失败限流
- 生产环境只允许 HTTPS。开发环境可以使用明确标记的本地 HTTP
- 防火墙默认只开放管理网络需要的端口
- 审计日志不记录密码、Cookie 或完整输入内容，只记录动作类型、用户、结果和时间
- 代理 Unix socket 使用文件权限和 systemd 服务用户隔离
- 所有配置变更做语法校验、范围校验和版本迁移

PiKVM 的代码、脚本和资源需要逐项检查许可证。可以借鉴其组件边界和行为，
是否复用代码必须在引入前完成 GPL 兼容性评估，并把第三方许可证放入发布包。

## 8. 建议的仓库结构

```text
ohmykvm/
├── Cargo.toml
├── crates/
│   ├── kvm-server/        # HTTP、认证、会话和控制租约
│   ├── kvm-protocol/      # REST、WebSocket 和代理消息类型
│   ├── capture-agent/     # V4L2/UVC 采集和视频指标
│   ├── hid-agent/         # HID 报告、独立超时与 release_all
│   ├── power-agent/       # 可选隔离 GPIO 电源控制
│   ├── device-agent/      # 设备发现和能力检测
│   └── kvm-common/        # 配置、错误、日志和版本信息
├── web/
│   ├── package.json
│   ├── src/
│   │   ├── app/
│   │   ├── features/kvm/
│   │   ├── features/auth/
│   │   ├── features/settings/
│   │   └── api/
│   └── vite.config.ts
├── packaging/
│   ├── systemd/
│   ├── configfs/
│   └── install.sh
├── docs/
│   ├── PROJECT_PLAN.md
│   ├── HARDWARE_BRINGUP.md
│   └── PROTOCOL.md
└── tests/
    ├── protocol/
    ├── hid/
    └── hardware/
```

## 9. 开发阶段

### 阶段 0　验证硬件

按[实机验收清单](HARDWARE_BRINGUP.md)记录系统镜像、内核、设备树版本和 USB 拓扑。
先验证 PoE 供电、千兆链路和真实视频，再用最小 ConfigFS 测试配置验证键鼠。阶段 1 可同步开展。

通过条件为目标机识别键鼠，在稳定信号下采集、输入和网络传输并行至少 30 分钟。
平均采集帧率达到协商值的 95% 以上，连续无帧时间小于 2 秒，无崩溃、意外掉线、重置或卡键。

### 阶段 1　建立 Rust 服务和模拟工作台

建立 Cargo workspace、配置加载、日志、健康检查和测试用会话。先在本机用带帧号的模拟
MJPEG 源和记录报告的模拟 HID 代理接通 React 工作台，默认只监听回环地址。
用可控时钟测试续约、失联、写入失败与旧连接迟到事件。用两个浏览器会话验证互斥控制、
注销断流和慢速查看。模拟结果不能替代硬件验收。

### 阶段 2　接入真实视频

实现 V4L2 枚举、能力选择、MJPEG 流、断线重连、丢帧指标和 React 视频面板。
结合 UHC07 的 USB 身份、物理路径和节点采集能力识别设备。重插后即使编号改变也能恢复。

### 阶段 3　接入真实键鼠

将测试配置固化为 ConfigFS 初始化单元，实现键鼠报告、租约、序号检查和 `release_all`。
验证真实目标机的固件和系统操作，控制服务退出后由 HID 代理独立释放输入。

### 阶段 4　完成控制台与安全配置

完成登录、角色、租约、审计、设置页、TLS、限流和初始化向导。加入浏览器失焦、
刷新、关闭标签页和保持 PoE 供电时的网络中断测试。

### 阶段 5　测试可靠性并准备发布

加入 watchdog、温度和健康指标，完成安装脚本、日志轮转、升级回滚说明和无显示器
启动测试。默认关闭未实现的电源控制。

### 阶段 6　评估可选功能

根据实际帧率、CPU 和带宽数据评估 H.264/WebRTC、音频、USB Mass Storage 和
更完整的 ATX 控制。

## 10. 验收标准

### 功能验收

- 冷启动后服务自动启动，浏览器可登录并看到实际 UHC07 画面
- 键盘可进入 BIOS/UEFI 并导航，支持鼠标的固件另测鼠标。Linux 和 Windows 均测试组合键、鼠标按钮、滚轮和相对移动
- 失焦、关闭标签页、断网或停止控制服务时，USB 可写则在最后一次有效续约后 3 秒内释放全部按键和按钮。USB 不可写时拒绝输入，恢复后先清零
- 同时只有一个控制者。切换控制者后，旧连接迟到的按键、`release_all` 和断开事件不得影响新控制者
- 查看者可以观看画面，但不能注入输入或执行电源动作
- 能力接口反映 UHC07 的真实格式和帧率，不返回硬编码的虚假能力

### 性能验收

- 固定接线和目标模式连续运行 8 小时，满足阶段 0 的帧率和稳定性要求
- 分别测试单个控制者和额外加入一名慢速查看者，每组每项至少记录 100 个样本，超时和失败单列，不计作成功
- 局域网视频延迟目标 P95 ≤ 300 ms。对拍目标机参考屏与浏览器计时器，支持 1080p30 时单测该模式
- 浏览器从按键事件到收到 HID 写入成功应答的往返延迟目标 P95 ≤ 100 ms。该指标包含回程，目标机应用响应另测
- 在连续采集时 CPU、内存、温度和 USB 错误保持在设备允许范围内
- 网络恢复后重新连接，默认只读。PoE 断电恢复后能从 microSD 冷启动，服务自启且不重放旧输入

### 安全验收

- 默认安装没有可用的默认密码
- 未登录请求无法获取视频、状态或控制通道
- 注销、会话过期或撤权后，既有 MJPEG 与控制连接关闭，受影响的客户端不能再获取新帧或发送输入
- 过期租约、重复序号和越界输入被拒绝并写入审计
- 代理 socket 不能被普通 LAN 客户端直接访问
- 配置和日志中没有密码、Cookie 和令牌

## 11. 主要风险与决策点

| 风险 | 影响 | 应对 |
| --- | --- | --- |
| UHC07 无可用采集节点或只支持特定格式 | 无画面或帧率受限 | 核实驱动和实测模式，有可解码的 MJPG 时直通，只有原始帧时评估编码 |
| PoE 断电或上游交换机重启 | KVM 停机，microSD 写入可能中断 | 限制日志写入，保留可恢复镜像，分别验证网络恢复与掉电自启 |
| USB Host 带宽或供电不足 | 采集掉帧、设备重置 | 带宽不足时降低源端数据量，外设供电不足时评估有源 Hub，重新执行耐久测试 |
| USB-C 1 兼作电源和 OTG | 电源回灌或无法枚举 | 先核对板卡和分离装置，再接目标机。无法确认则评估独立 HID 控制器 |
| OTG 口角色或设备树配置不正确 | 目标机看不到 HID | 固化设备树、ConfigFS 和 systemd 初始化，保留串口恢复路径 |
| RK3566 编码性能不足 | YUYV 模式延迟高 | 优先 UVC MJPEG，只有实测需要时再引入硬件编码 |
| 电源 GPIO 接线错误 | 可能损坏目标主板 | MVP 默认关闭，采用隔离电路并做独立硬件评审 |
| 复用 PiKVM 代码的许可证不兼容 | 发布受限 | 只借鉴公开行为和接口，复制代码前逐项完成许可证审查 |

## 12. 如何确定首版配置

设备枚举、EDID 检查、连续采集命令和记录模板集中在[实机验收清单](HARDWARE_BRINGUP.md)。
对通过验收的组合，按板卡版本、内核和采集卡身份记录兼容性。选择画面可读、满足延迟与稳定性
要求的模式作为默认值，保留已验证的低带宽模式。设备或驱动变化时重新探测，未验证的组合在
控制台标明。未通过供电与 HID 验证时只启用视频查看。

## 13. 第一版的明确取舍

第一版采用单目标、单控制者、MJPEG、无音频、无虚拟存储、无默认电源控制。这个
边界可以把风险集中在三个最关键的闭环上，也就是视频采集、USB HID 和安全会话。
UHC07 的未确认规格、Radxa OTG 枚举结果和 USB 供电能力是当前计划中最重要的
实机假设。

## 14. 参考资料

- [Radxa ZERO 3 官方文档](https://docs.radxa.com/en/zero/zero3)
- [ZERO 3E PoE HAT 产品页](https://radxa.com/products/accessories/zero-3e-poe-hat/)列出适用板型和安装配件。
- [Radxa 供电建议，见 FAQ 第 5 项](https://docs.radxa.com/en/zero/zero3/faq)用于 USB-C 供电选型。
- [PiKVM 视频模式](https://docs.pikvm.org/video/)用于评估首版 MJPEG 与后续 H.264/WebRTC 的取舍。
- [PiKVM USB 配置](https://docs.pikvm.org/usb/)用于核对 HID 功能组合。首版只启用键盘和相对鼠标。
- [PiKVM API](https://docs.pikvm.org/api/)用于参考设备状态和事件推送。本项目独立定义租约与消息格式，不保证接口兼容。
- [PiKVM GitHub 仓库](https://github.com/pikvm/pikvm)
- [V4L2 API 文档](https://www.kernel.org/doc/html/latest/userspace-api/media/v4l/v4l2.html)
- [Linux USB Gadget ConfigFS 文档](https://www.kernel.org/doc/html/latest/usb/gadget_configfs.html)
- [Linux HID Gadget 文档](https://docs.kernel.org/usb/gadget_hid.html)

参考 PiKVM 时优先参考设备分层、会话安全、输入释放和故障恢复行为。引入任何
第三方代码、脚本或资源前，单独记录其版本、许可证和修改方式。
