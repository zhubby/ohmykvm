# ZERO 3E + RA023 PoE HAT 与 UHC07 实机验收清单

这份清单配合[项目设计](PROJECT_PLAN.md)使用。软件开发、模拟器回归和发布门禁完成前，
不开始本清单的真机测试。第 1 至 5 节用于软件门禁之后的首轮硬件验证，第 6 节用于硬件
联调与发布验收。**当前所有实测结果均为空**。记录板卡版本、系统镜像、
内核、设备树、目标机固件、采集卡批次、接线和测试日期，保留脱敏后的原始输出。

硬件未就绪不会阻塞软件开发。阶段 0 至 7 应使用本机模拟设备完成控制面、前端、代理抽象、
故障注入、部署和自动化回归。只有项目计划阶段 0 至 7 的软件门禁全部通过，才进入阶段 8 的
ZERO 3E、RA023 和 UHC07 bring-up。任何硬件异常都要记录并回到对应的软件接口或接线方案
评审，不能通过关闭输入释放、认证或其他安全保护来绕过验收。

## 1. 独立供电并建立基线

先安装官方 [ZERO 3E PoE HAT](https://docs.radxa.com/en/zero/zero3/accessories/3e-poe-hat)，
固定铜柱和螺丝，并使用支持 IEEE 802.3af、Mode A 的千兆 PoE 交换机。暂不接目标机 USB、
网卡和 Hub。确认能从 PoE 冷启动、获取 DHCP 地址、登录且无反复重启。ZERO 3E 使用 microSD，
应先准备高耐久卡并保留可恢复镜像。
在 Radxa Linux 上准备 `usbutils`、`v4l-utils`、`alsa-utils`、`udev` 和 GNU `coreutils`。
以下命令按 Bash 编写，除特别标明外都在 Radxa 执行。

```bash
uname -a
cat /etc/os-release
lsusb
lsusb -t
v4l2-ctl --list-devices
arecord -l
ls /sys/class/udc
```

此时允许没有录音设备或视频节点。记下已有设备，后续用插拔前后的差异确认归属。
空的 UDC 目录表示当前系统没有暴露 USB 设备控制器，先检查设备树、USB 角色和内核支持。

## 2. 确认 UHC07 的视频和音频接口

目标机 HDMI 输出接 UHC07，采集卡 USB-C 接 ZERO 3E 的 USB 3 Host。
在目标机显示未加密、带秒表或帧号的测试图。重复第 1 节的设备枚举，对照新出现的
总线号、设备号、VID/PID、驱动和实际链路速率。重插后总线上的设备号可能变化。

```bash
read -r -p '输入 lsusb 中的总线号和设备号，如 001:004 > ' usb_device
lsusb -s "${usb_device:?}" -v
read -r -p '输入候选视频节点的完整路径 > ' video
udevadm info --query=property --name="${video:?}"
v4l2-ctl -d "$video" --all
v4l2-ctl -d "$video" --list-formats-ext
arecord -l
```

只对属于该 USB 设备且支持视频采集与流式 I/O 的节点继续测试。检查 `Device Caps`
中的 `Video Capture` 或 `Video Capture Multiplanar` 以及 `Streaming`。排除元数据节点和
板载编解码器。记录稳定的 by-id 或 by-path 路径，路径缺失时保留 USB 端口拓扑与接口号。

| 观察结果 | 后续处理 |
| --- | --- |
| 无新增 USB 设备 | 先排查 Host 口、连接器、供电与内核日志 |
| USB 已枚举，未出现可采集节点 | 核对 Video 类接口、驱动绑定、内核配置和访问权限。若确认需专用驱动，暂停该卡直通方案，评估 Linux ARM64 驱动或替代采集卡 |
| 有可用 V4L2 节点 | 记录驱动名。即使驱动不是 `uvcvideo`，也能先验证 V4L2 读帧 |
| 出现新增录音端点 | 对照 USB 父设备和 `snd-usb-audio` 绑定。仅记为可枚举，音频内容与同步另测 |
| 未发现录音端点 | 记录未发现或检测失败的原因，首版无音频，视频验收继续 |

## 3. 验证 HDMI 输入与真实画面

1. 从**目标机**的显示设置读取当前输出分辨率和刷新率。Linux 目标机可用下面的命令查看
   已连接的 HDMI 输出。若有多个输出，用插拔前后的差异确定接到 UHC07 的接口。
   `edid-decode` 可选。EDID 描述接受的时序，当前启用的时序另行记录。

```bash
for port in /sys/class/drm/card*-HDMI-A-*; do
    [ -r "$port/status" ] || continue
    printf '%s ' "$port"
    cat "$port/status"
    [ "$(cat "$port/status")" = connected ] || continue
    cat "$port/modes"
    if command -v edid-decode >/dev/null; then edid-decode "$port/edid"; fi
done
```

2. 用预览工具或已实现的工作台观看测试图，确认帧号递增、文字可读、比例正确。
   冷启动目标机，验证自检、BIOS/UEFI、系统登录和桌面。逐次切换分辨率、拔插 HDMI、
   关机再开机，记录黑屏时长、是否自动恢复和无信号时采集卡是否持续输出占位帧。
3. 使用普通桌面作对照。若信号源明确报告 HDCP 保护，记录限制，使用未受保护的信号完成验收。
   单凭黑屏无法判断 HDCP，需排查 EDID、线材和输入时序。无证据时记为未知。

## 4. 选择模式并连续采集

先关闭预览，保证节点只有一个采集进程。继续使用第 2 节选定的 `video` 变量。
从实际枚举列表选择格式、宽高和帧率。对每种拟采用的格式，分别测试设备列出的
720p30、1080p30 和最高候选模式。缺失的组合记为不支持。

```bash
read -r -p '按枚举结果输入 FOURCC 宽 高 帧率，空格分隔 > ' fmt width height fps
v4l2-ctl -d "${video:?}" \
    --set-fmt-video="width=${width:?},height=${height:?},pixelformat=${fmt:?}" \
    --set-parm="${fps:?}" --get-fmt-video --get-parm
```

核对驱动回读值。若驱动自动替换格式或帧率，记录实际组合并重新选择。用同一条采集
命令再次设置并回读，避免节点重新打开后恢复默认模式。以下测试丢弃图像数据，不保存屏幕内容。

```bash
timeout --kill-after=5s 30m v4l2-ctl -d "${video:?}" \
    --set-fmt-video="width=${width:?},height=${height:?},pixelformat=${fmt:?}" \
    --set-parm="${fps:?}" --get-fmt-video --get-parm \
    --stream-mmap=4 --stream-to=/dev/null
result=$?
printf 'timeout exit = %s\n' "$result"
```

GNU `timeout` 正常到时通常返回 124。仍需检查全程帧率、是否停止出帧、内核日志中的 USB
断连与重置。仅凭退出码无法判断采集成功。优先选能在浏览器解码、持续稳定的 `MJPG` 模式。
若只有 `YUYV`，先降低采集分辨率或帧率，再测 JPEG 编码的 CPU 和延迟。
例如 1920 × 1080 × 2 字节 × 30 fps 约为 995 Mbit/s，超过 USB 2.0 高速链路
的 480 Mbit/s 标称值。板端压缩无法减少采集卡到板端这段原始数据的带宽。

## 5. 验证 USB 键鼠与并发负载

**接入目标机 USB 前**，按 [ZERO 3E V1.2 原理图第 18、19 页](https://dl.radxa.com/zero3/docs/hw/3e/radxa_zero_3e_v1200_schematic.pdf#page=18)
核对供电路径和 VBUS 隔断器的防回灌能力。原理图显示 USB-C 1 VBUS 与板内 `+5V_INPUT` 共用，
不能把目标机的 5 V 通过普通 USB 线接回板内。应保留 D+/D−、地线和正确的 Type-C 角色识别，
先在限流电源和空载目标机上验证，再做冷启动、目标机关机、拔插和重新枚举测试。不能确认时保持 PoE
供电并不接目标机 USB，评估独立 HID 控制器。禁止用普通并联 Y 线把两路 5 V 相连。

以下检查针对板载 Gadget 路线。先在测试系统上用受控的 ConfigFS 初始化单元配置
Boot 键盘和相对鼠标，绑定 UDC。该单元属于后续实现，仓库尚未提供。

```bash
ls /sys/class/udc
ls -l /dev/hidg*
for state in /sys/class/udc/*/state; do
    [ -r "$state" ] && cat "$state"
done
```

- 在目标机确认两个 HID 接口和实际输入。UDC 显示 `configured` 只能说明已完成 USB 配置。
  用键盘进入固件设置并导航，固件支持鼠标时再测鼠标。在 Linux 和 Windows 中复测组合键、
  修饰键、相对移动、按住拖动和滚轮。
- 目标机关机和 USB 拔插时，ZERO 3E 保持 PoE 在线且无重启。目标机恢复后重新枚举，首次报告为
  全释放状态。目标机关机后有些主板仍提供 USB 待机电，需另测拔掉目标机 USB 数据连接。
- 选定模式下同时采集、操作 HID 并通过 Wi-Fi 传输数据至少 30 分钟，记录实际吞吐、温度、
  帧率和 USB 错误。若加 Hub 或网卡，重做并发测试。要求无崩溃、意外掉线、设备重置或卡键，
  平均采集帧率至少达到协商值的 95%。在固定信号下连续 2 秒无帧判失败。

## 6. 软件联调与发布验收

以下数值为设计目标。每组记录模式、网络、浏览器、观看人数与测量方法。分别测试单个
控制者以及增加一个慢速查看者的情况。每组延迟各取至少 100 个样本，按升序取第 95 百分位。

| 测试 | 操作与通过条件 |
| --- | --- |
| 视频 | 目标机镜像输出毫秒计时器，同一相机同时拍参考屏和浏览器。报告两屏读数差及参考屏误差。局域网目标 P95 ≤ 300 ms，支持 1080p30 时单测该模式 |
| 输入 | 浏览器用同一单调时钟测按键事件到对应 HID 写入成功应答的往返时间。P95 ≤ 100 ms，写入失败或应答超时单列为失败。该值包含回程，不代表目标机应用响应时间 |
| 释放 | 按住修饰键和鼠标键，分别失焦、断网、关闭页面、停止控制服务。USB 可写时，从最后一次有效续约起 3 秒内恢复全释放。USB 不可写时禁止接收新输入，恢复后先清零 |
| 交接与权限 | 新控制者接手后，旧连接的输入及释放事件均无效。查看者不能控制。注销、会话到期或撤权后，关联视频和控制连接关闭，不能再收到新帧 |
| 恢复与耐久 | 分别重插 HDMI、采集卡和目标机 USB，记录恢复时间。分别测试 PoE 网络中断、PoE 交换机端口重启和真正 PoE 断电恢复。再固定接线连续运行 8 小时，复核第 5 节并发指标、内存占用趋势与温度 |

### 每次测试的记录模板

| 项目 | 记录 |
| --- | --- |
| 板卡、镜像、内核、供电、接线、网络 | 待测 |
| HDMI 时序、EDID、固件画面、HDCP、恢复时间 | 待测 |
| USB VID/PID、驱动、速率、稳定路径、ALSA 端点 | 待测 |
| 格式、协商及实测帧率、最长无帧间隔、USB 错误 | 待测 |
| HID 枚举、释放、重连、交接 | 待测 |
| 浏览器帧率、带宽、视频与输入 P95、失败次数 | 待测 |
| 运行时长、峰值温度、内存趋势、结论与遗留项 | 待测 |
