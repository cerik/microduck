# 05 Radxa Zero 3W：从一块全新主板到 microduck 环境

> ⚠ **装机套件没有跟到本仓库。** 本文里的 `radxazero3w_install/`（`build/`、`rescue/`、`deploy.sh`、`pack.sh`）留在旧仓库 `E:\Work\Microduck\microduck`。本仓库的装机路径是上游的 [`scripts/provision.sh`](../scripts/provision.sh)、[`scripts/install.sh`](../scripts/install.sh)、[`scripts/setup-board.sh`](../scripts/setup-board.sh) 和 `cargo xtask package`；这台机器要的那份配置是 [`deploy/profiles/radxa-hd1910.toml`](../deploy/profiles/radxa-hd1910.toml)。下面按旧套件写的步骤仍然说明了板子要满足什么，只是命令不再逐字对应。


> 板子：Radxa ZERO 3W（RK3566，aarch64）
> 系统：**Armbian 26.8.1 trixie**（Debian 13），内核 `6.1.115-vendor-rk35xx`
> 编译机：Ubuntu 虚拟机（x86_64）
> 本文假设：**板子上一个东西都没接**（没有 HAT、没有舵机、没有 IMU、没有摄像头、没有 HDMI）
>
> 一句话原则：**板子上不编译任何东西。** 二进制在编译机上编好、打成部署包，板子只做"解包 + 装 + 重启"。

---

# 采用国内源安装程序：

sudo sed -i 's|http://deb.debian.org/debian|https://mirrors.aliyun.com/debian|; s|http://security.debian.org/|https://mirrors.aliyun.com/debian-security/|' /etc/apt/sources.list.d/debian.sources
sudo apt-get update

---

## 0. 先明确"什么都没有接"时的预期

这一条放在最前面，因为它决定你怎么判断成功：

| 检查项 | 空板（没接任何东西）时应为 |
|---|---|
| `systemctl is-active robotd` | `active` |
| `systemctl is-enabled robotd` | `enabled` |
| `/dev/ttyS2` | **存在**（overlay 开了就有，和接不接舵机无关） |
| `fuser /dev/ttyS2` | 只有 `robotd` 一个进程 |
| `robotctl health` | `degraded: no robot on the motor bus ...` |
| `robotctl health` 里 `imu` | `not ready` |
| `journalctl -u robotd` | 一条 `motor register check failed ... is servo power on?` 反复出现 |

**`degraded` 是正确结果，不是故障。** 板子没接舵机，总线读不到任何 ID 当然超时。
等 HAT 和舵机接上，这一行会自动从 `degraded` 变成 15 个舵机在线（见 §8）。

---

## 1. 前提

### 1.1 硬件

| 项 | 要求 |
|---|---|
| 板子 | Radxa ZERO 3W，1 GB / 2 GB / 4 GB 都可 |
| 存储 | microSD ≥ 16 GB（本机实测 30 GB 可用，装完用掉约 2 GB） |
| 网络 | 有线或 Wi-Fi 均可；**板子能 ssh 进去**是后面所有步骤的前提 |
| 电源 | USB-C 供电即可（5 V / 2 A 以上） |

### 1.2 系统镜像

必须用 **Armbian**，不要用 Radxa 官方 Debian/Ubuntu 镜像。原因只有一个但很硬：

| 镜像 | GStreamer | `mediad`（摄像头） |
|---|---|---|
| Armbian 26.8.1 trixie（Debian 13） | 1.26.2 —— **与编译机 sysroot 同版本** | 可用 |
| Radxa 官方 Debian 11 | 1.18.5 | **永远不可用**（`undefined symbol: gst_element_request_pad_simple`） |

`robotd`、舵机总线、策略推理都不依赖 GStreamer，所以官方镜像也能跑机器人——只是摄像头废掉。
除此之外两套镜像的开 UART 机制完全不同（`armbianEnv.txt` vs `dtbo` + `u-boot-update`），
Armbian 那条是仓库原本就在用的路径。

镜像选择：

| 推荐 | 说明 |
|---|---|
| `Armbian 26.8.1 Minimal (CLI)`，**Debian 13**，内核 **vendor 6.1.115** | 无桌面，376 MB；vendor 内核带 Radxa BSP（HAT 的音频/设备树都在里面） |

**不要选 `current 6.18` 内核**：HAT 的音频编解码与 Zero 3 的 overlay 都在 vendor 分支里。

### 1.3 账号与网络（本机实测的取值）

| 项 | 值 |
|---|---|
| 板子 IP | `192.168.3.182` |
| 普通用户 | `user` / `user`（在 `sudo` 组） |
| root | `root` / `root` |
| 主机名 | `radxa-zero3` |
| 编译机 | `192.168.3.183`，`user` / `user`，仓库 `~/dev/microduck`，分支 `RadxaZero3W` |

两台的地址都是 **DHCP 分配**，换网络或重启路由器就会变（编译机此前是 `.181`）。下面的命令里
把它们换成你当次的实际地址即可，其余一个字都不用改。

---

## 2. 板子开局（烧卡 → 首次启动 → 能 ssh）

### 2.1 烧卡

1. 用 Armbian Imager 或 `dd` / balenaEtcher 把 §1.2 的镜像写到 microSD。
2. 插卡、上电、等首次启动（首次会扩分区并重启一次，约 2–3 分钟）。

### 2.2 首次登录

三条路，任选一条能进去就行：

| 方式 | 说明 |
|---|---|
| HDMI + 键盘 | 最省事，装完 microduck 之前 HDMI 一直可用 |
| 路由器 DHCP 列表 | 主机名 `radxa-zero3`，找到 IP 后 `ssh user@<IP>` |
| UART2 调试串口 | Armbian 出厂 `console=both`，把 UART2 当控制台用，**波特率 1500000**。注意这正是后面要交给舵机总线的那对引脚，装完 microduck 就不能再用了 |

Armbian 首次开机会要求：

| 提示 | 选什么 |
|---|---|
| 设置 root 密码 | `root`（或你自己的） |
| 创建普通用户 | `user`，密码 `user` |
| 时区 / 语言 | 随意，不影响 |
| 是否预装 Docker 等 | 不需要 |

### 2.3 联网

```bash
# 有线：插上就好
# Wi-Fi：
sudo nmtui            # 或 armbian-config
ip -brief addr        # 确认拿到地址
ping -c1 deb.debian.org
```

### 2.4 装完这一节后应该成立的四条

```bash
cat /etc/armbian-release | head -3     # BOARD=radxa-zero3
uname -r                               # 6.1.115-vendor-rk35xx
free -m | sed -n 2p                    # 约 1900 MB 总量
df -h / | tail -1                      # 至少 10 GB 可用
ssh user@<板子IP> 'echo ok'             # 从编译机能进去
```

---

## 3. 编译机：部署包必须在这里生成

**板子上不装 Rust、不装 gcc、不 `cargo build`。** 全部编译在编译机上完成，
产物是一个 tar.gz；板子只接收它。

### 3.1 一次性准备工具链

```bash
ssh user@192.168.3.183
cd ~/dev/microduck
git rev-parse --abbrev-ref HEAD          # RadxaZero3W
./radxazero3w_install/build/01-toolchain.sh
```

它会准备：Rust 1.94.1、`aarch64-unknown-linux-gnu` target、`cargo-zigbuild`、`zig`、
以及 aarch64 sysroot（`padd` 要 libudev、`mediad` 要 GStreamer 的头文件）。

体检（只读，随时可跑）：

```bash
./radxazero3w_install/build/01-toolchain.sh --check
```

### 3.2 出包

```bash
CARGO_BUILD_JOBS=1 ./radxazero3w_install/build/02-make-package.sh
```

产物只有一个文件：

```
radxazero3w_install/bundle/microduck-bundle-<sha7>-b<epoch>-aarch64.tar.gz
```

它里面有：13 个二进制、11 个 systemd unit、7 个策略 ONNX、ONNX Runtime 1.28.0。
约 39 MB。同目录的 `VERSION` 记录了来源 commit、每个策略和整个包的 sha256。

> 只改了策略 / `robotd.toml` / 板端安装脚本、没改 Rust 时，加 `--no-build` 出包，
> 约 2 分钟。它有一道保险：任何 `.rs`/`Cargo.toml` 比已有二进制新，就直接失败，
> 不会给你"新包名旧二进制"。

---

## 4. 装之前的三项检查

把包放到板子上（怎么传你自己定，`scp` 就行），解开：

```bash
mkdir -p ~/duck-bundle
tar xzf microduck-bundle-*.tar.gz -C ~/duck-bundle
cd ~/duck-bundle && ls
#   install.sh  status.sh  uninstall.sh  setup-gstreamer.sh
#   payload/  policies/  ort/  profiles/  MANIFEST.sha256  VERSION  BUILD-INFO
```

然后：

```bash
# ① 包是完整的（install.sh 自己也会做同一件事：sha256sum -c MANIFEST.sha256）
sha256sum -c MANIFEST.sha256 --quiet && echo "manifest OK"

# ② 这是 Armbian，不是 Radxa 官方镜像
ls /boot/armbianEnv.txt          # 必须存在

# ③ 当前还没被 robotd 占过 /dev/ttyS2（空板本来就没有）
ls -l /dev/ttyS2 2>&1            # 现在应该是「No such file」，装完重启才出现
```

---

## 5. 安装

### 5.1 先空跑

```bash
sudo ./install.sh --dry-run
```

它会把**将要做的每一步**打印成 `would run: ...`，不碰系统。逐条确认：改哪个文件、
装到哪、启用哪些 unit。任何一条不合适，现在停。

### 5.2 真装

```bash
sudo ./install.sh 2>&1 | tee /tmp/install.log
```

> **不要** `sudo ./install.sh | head`：`head` 读够就关管道，脚本收到 SIGPIPE 会中途退出，
> 后面的"启用服务"就不执行了——看起来像装坏了，其实是管道的问题。

### 5.3 重启

```bash
sudo reboot
```

必须重启：设备树 overlay 是 bootloader 阶段读的，`/dev/ttyS2` 在那之后才存在。

> 编译机上也可以一条命令做完"传包 + 解包 + 安装"：
> `./radxazero3w_install/deploy.sh`（`BOARD=user@<IP>` 可换板子，`--dry-run` 只预览）。
> 它只是把上面几步串起来，不编译任何东西。

---

## 6. 安装器到底做了什么

它只做"拷贝 + systemctl"，不编译、不下载、不联网。

### 6.1 板子开局（Armbian 必需的四步）

| 改什么 | 从 → 到 | 不改会怎样 |
|---|---|---|
| `/boot/armbianEnv.txt` 的 `overlay_prefix` | `rk35xx` → `rk3568` | 镜像里的 overlay 叫 `rk3568-*`；前缀错就一个都加载不到，**静默**启动成功但**没有 `/dev/ttyS2`** |
| 同上 `overlays=` | 追加 `uart2-m0` | 没有 `/dev/ttyS2`。这个 overlay 顺带把 Rockchip 的 FIQ debugger 关掉（它默认占着 UART2） |
| 同上 `console=` | `both` → `display` | `console=both` 展开成 `console=ttyS2,1500000`：内核 printk 以 1.5 Mbps 打进 1 Mbps 的舵机事务，偶发咬掉应答 |
| getty | mask `serial-getty@ttyS2` 与 `serial-getty@ttyFIQ0` | getty 会**读**这个口，把舵机回包吃掉 → 所有舵机都像没接 |

副作用一个，必须知道：**串口调试控制台会消失**（`/dev/ttyFIQ0` 不再存在，3 针口不再有 shell）。
HDMI 与 ssh 都在。想要一条"随时能进"的通道，见 §9。

### 6.2 装文件

| 位置 | 内容 |
|---|---|
| `/opt/robot/daemon/bundle-<版本>/` + `current` 软链 | 13 个二进制、unit、脚本、模型 |
| `/usr/local/bin/robotctl` → `current/bin/robotctl` | 命令行 |
| `/etc/systemd/system/*.service` `*.timer` | 11 个 unit |
| `/usr/local/lib/libonnxruntime.so.1.28.0` + 软链 + `ldconfig` | `robotd` 用它跑策略 |
| `/opt/robot/policies/releases/bundle-<版本>/` + `current` | 7 个策略 ONNX，带 `.source` 标记，不会被 seed 脚本覆盖 |
| `/etc/robot/robotd.toml` | **只在不存在时**写入（已有的配置一律保留） |
| `robot` 组、`btd`/`mediad`/`padd`/`netpadd`/`nfcd`/`tofd` 的 sysusers | `robotd`/`configd`/`updaterd` 以 **root** 跑（`Group=robot`）；其余 daemon 各用自己的账号 |

### 6.3 启用哪些服务

| unit | 默认 |
|---|---|
| `robotd` | **启用** |
| `configd` | **启用** |
| `mediad` `btd` `tofd` `nfcd` `padd` `netpadd` `updaterd` | 不启用（要有对应硬件才开，`--all-units` 可全开） |

装完会 `robotctl health` 打一次；空板上它一定是 `degraded`，见 §0。

### 6.4 `robotd.toml` 里跟这套硬件有关的值

安装包带的是 `profiles/radxa-hd1910.toml`：

| 键 | 值 | 为什么 |
|---|---|---|
| `[bus] port` | `/dev/ttyS2` | HAT 的舵机总线 |
| `[bus] protocol` | `feetech-sts` | HD-1910 是 Feetech SCS/STS v1，不是 Dynamixel |
| `[bus.feetech] baud_rate` | `1000000` | HD-1910 出厂 1 Mbps；RK3566 的 UART 能整除出 1 Mbps |
| `[bus.feetech] p_scale` | `0.5` | Feetech 的 P 寄存器 0–254，不是 XL330 的 `kP` |
| `[bus.imu] source` | `bus` | IMU 模块在总线上的 ID 200 |
| `[bus.imu] gyro_lsb_per_dps` | `16.4` | `DK_IMU2TTL` 固件把陀螺标度改过（原始 57.1429），写错不会报错，只会让角速度读成真值的 28.7% |
| `[bus.imu] mount` | `[0.7071, 0, 0.7071, 0]` | Zero 3 的安装朝向（绕 Y 轴 90°） |
| `[policy] gain` | `12` | 配 `p_scale 0.5` 得有效 P≈6，落在训练时的 2.5–10 内；200 会抖 |
| `[policy] action_scale` / 低通 | `1.0` / `1.0` | HD-1910 策略按 1.0 训的，XL330 原型那套 0.9 / 0.5 会让动作缩小 10% |

---

## 7. 验收

### 7.1 一条命令

```bash
sh ~/duck-bundle/status.sh
```

（`status.sh`、`uninstall.sh`、`setup-gstreamer.sh` 都在包根目录，和 `install.sh` 并排；
它们只在部署阶段用，装完整个 `~/duck-bundle` 可以删掉。）

它打印：release / config / health / 日志摘要 / 3 秒实时状态 / gravity 对照表。

### 7.2 逐条

```bash
# ① 串口设备在
ls -l /dev/ttyS2                 # crw-rw---- root dialout

# ② 只有 robotd 占着它（没有 agetty！）
sudo fuser -v /dev/ttyS2

# ③ 服务开机自启且正在跑
systemctl is-enabled robotd configd      # enabled / enabled
systemctl is-active robotd configd       # active / active

# ④ 版本一致（各行 revision 必须相同；updaterd 未启用会显示 unavailable）
robotctl version

# ⑤ 总线配置真的是生效的那一份
sudo journalctl -u robotd -b -q | grep -E 'opening the servo bus|body IMU'
#   opening the servo bus port=/dev/ttyS2 protocol="feetech-sts" baud_rate=1000000 p_scale=0.5
#   body IMU on the servo bus id=200 lsb_per_dps=16.4 mount=[0.7071...,0.0,0.7071...,0.0]

# ⑥ 空板的正常健康状态
robotctl health
```

### 7.3 掉电重启后仍然成立

```bash
sudo reboot
# 等 60 秒
ssh user@<板子IP> 'systemctl is-enabled robotd; systemctl is-active robotd; ls -l /dev/ttyS2'
```

`enabled` + `active` + `ttyS2` 都在，才算装完。只有 `active` 没有 `enabled`，说明是手工起的服务。

---

## 8. 把 HAT / 舵机 / IMU 接上之后

装完之后加硬件**不需要重装软件**，只需要：

1. 断电接线（HAT 用 JST EH 2.5 mm，HD-1910 是 AMP 2.0，脚序不同，必须交叉 1↔3：详见 [01](01-整机接线.md)）。
2. 上电，等 10 秒。
3. 自检：

```bash
robotctl health              # 应变成 15 个舵机 present，imu.ready
sudo fuser -v /dev/ttyS2     # 仍然只有 robotd
```

4. IMU 朝向验收（这一步电气检查查不出来）：

```bash
robotctl monitor
```

| 姿态 | `gravity` 应为 |
|---|---|
| 直立 | `[0, 0, -1]` |
| 低头 90° | `[+1, 0, 0]` |
| 侧躺 | `[0, ±1, 0]` |

不对就改 `/etc/robot/robotd.toml` 的 `[bus.imu] mount` 再 `sudo systemctl restart robotd`，
**不要改策略**。

---

## 9. 一条"随时能进"的通道（强烈建议在装完当天做）

装好机器人以后，3 针调试口归了舵机总线。如果哪天换了局域网、不知道 IP、又没有 HDMI，
就进不去了。套件里有一个专门解决这个的东西，两条独立通道：

```bash
# 把 radxazero3w_install/rescue/ 拷到板上，然后
sudo ~/rescue/setup-console.sh --no-uart    # 只把 USB-C 变成串口（一个引脚都不占）
sudo reboot
sudo ~/rescue/setup-console.sh --status
```

之后任意一根 **数据** USB-C 线 + 任意电脑，都会出现一个串口（Windows：`USB Serial Device (COM1x)`，
115200 登录），**与 IP、HDMI、舵机总线都无关**。

要连内核启动日志也看，就用 `--uart3`（40 pin 的 3/5）或 `--uart5`（32/33，不占 HAT 的 I2C3）。
完整步骤、接线、排障见 **[06-RadxaZero3W-调试控制台.md](06-RadxaZero3W-调试控制台.md)**。

---

## 10. 用网页遥控机器人（不需要摄像头）

浏览器那一页（`mediad/webclient/index.html`）**是编进 `mediad` 二进制里的**，由它自己 serve：

- 页面地址：`http://<板子IP>:8443/`
- 页面上看到什么、能不能控制，全由 `mediad` 决定

所以"用网页控制机器人"这件事，等价于"让 `mediad` 跑起来"。**不装摄像头也能用**，但需要 GStreamer，
而且要分三层装——少任何一层都起不来或出不了画面。

### 10.1 三层依赖，一层比一层严格

| 层 | 需要什么 | 缺了会怎样 |
|---|---|---|
| ① 运行时库 | `libgstreamer1.0-0`、`libgstreamer-plugins-base1.0-0`、`libgstreamer-plugins-bad1.0-0`（含 `libgstwebrtc`）、`libnice10` | `mediad` **连进程都起不来**：`error while loading shared libraries: libgstwebrtc-1.0.so.0` |
| ② `webrtcsink` | 来自 `pollen-robotics/microduck-gst-plugins` 的预编译插件 | 进程能起来，但**没有会话**——页面连不上（`webrtcsink` 是 Debian 任何套件都没有的 gst-plugins-rs 插件） |
| ③ H.264 编码器 | `mpph264enc`（Rockchip MPP，需要 `/dev/mpp_service`）、`v4l2h264enc`（V4L2 硬件编码节点）、或 `x264enc`（纯软件，`gstreamer1.0-plugins-ugly`） | 管线要求 `video/x-h264`，一个编码器都没有 → **no producer at all**，页面照样连不上 |

> 关键点：`mediad` 把编码格式**限定成 H.264**（`webrtcsink` 的 `video-caps = video/x-h264`），
> 所以即使"只是控制、不看画面"，也必须有一个 H.264 编码器在，否则会话建立不起来。
>
> 三个编码器里最省事的是 `x264enc`（apt 一条就有），但 `setup-gstreamer.sh` 明确提醒它
> **"shares four Cortex-A55s with robotd's 50 Hz control loop"**——软件编码和 50 Hz 控制循环抢 CPU。
> 只是偶尔打开页面看看、调一调没问题；一边走一边长时间开视频要留意。

### 10.2 一次装齐：`setup-gstreamer.sh`

这个脚本就在解开的包根目录，和 `install.sh` 并排（`status.sh`、`uninstall.sh` 也在那儿），
它做上面三层（apt 运行时 + 下载 pinned 插件 + 逐项验证）：

```bash
sudo ~/duck-bundle/setup-gstreamer.sh
```

它会把自身留一份到 `/usr/local/sbin/robot-setup-gstreamer`，所以之后 `~/duck-bundle` 删掉了也能再跑：

```bash
sudo /usr/local/sbin/robot-setup-gstreamer     # 再体检一次；已装好的步骤会秒过
```

**跑起来长这样**（每一步带编号和耗时，下载带大小和进度，200 多条包不再是一片空白）：

```text
==> [1/5] runtime packages
==> installing: gstreamer1.0-tools gstreamer1.0-plugins-base ...
    download: 96.4 MB/104 MB of archives.
    disk:     412 MB of additional disk space will be used.
    ... apt 自己的百分比
    372 s
==> [3/5] prebuilt plugins v3
==> verifying against the sha256 pinned in this script
==> downloading microduck-gst-plugins-v3-aarch64.tar.gz
    https://github.com/.../microduck-gst-plugins-v3-aarch64.tar.gz
    ... curl 的进度条
    installed libgstrswebrtc.so (9914800 bytes)
    41 s
...
==> ready — webrtcbin, webrtcsink and webrtcsrc are registered; mediad can start.
```

**退出码就是结论**：`0` = `mediad` 能起；`1` = 插件没装上（最后一行会写 `NOT ready` 和缺哪个）。
不要只看"脚本跑完了"——这正是 0.17.2 那次踩的坑：下载失败只打了一句 warning，退出码却是 0。

下载的东西缓存在 `/var/cache/robot/downloads`：中断后重跑是**续传**，已经下完的 5.4 MB 插件包
直接复用（`using cached ... (sha256 verified)`），不会再拉一遍。`curl` 现在有
`--connect-timeout 15 --max-time 300 --retry 4`，国内访问 GitHub 那种"连上要 15 秒"不会再像卡死。

它会打印一段体检结果，重点看这几行：

```
webrtcbin        present
webrtcsink       present
webrtcsrc        present
mpph264enc       present
x264enc          present
```

- 没有摄像头也没关系：`v4l2h264enc` 要的是 V4L2 编码节点、`mpph264enc` 要的是 `/dev/mpp_service`，
  两个都没有时只要 `x264enc` 在（来自 `plugins-ugly`，脚本会装）就能出画面。
- 手动确认（**必须带 `GST_PLUGIN_PATH`**，否则已装好的插件也会报 `No such element`）：

```bash
GST_PLUGIN_PATH=/usr/local/lib/gstreamer-1.0 gst-inspect-1.0 webrtcsink >/dev/null && echo "② webrtcsink ok"
gst-inspect-1.0 x264enc     >/dev/null && echo "③ software H.264 ok"
GST_PLUGIN_PATH=/usr/local/lib/gstreamer-1.0 gst-inspect-1.0 mpph264enc >/dev/null && echo "③ hardware H.264 ok (optional)"
```

### 10.3 让 `mediad` 用测试图源（没有摄像头时的正确设置）

`[media] source` 只接受两个值：`camera`（默认）和 `test`。`test` 用的是
`videotestsrc`，而它的用途在代码注释里写得很明确：

> *A test pattern … for a board with no camera: the session exists, so **signalling, negotiation,
> the datachannel and the control API are all reachable**.*

也就是：**没有摄像头，但网页的控制通道完全可用**，画面上是测试图案。

```bash
sudo sed -i 's/^source *= *"camera"/source = "test"/' /etc/robot/robotd.toml
grep -A4 '^\[media\]' /etc/robot/robotd.toml      # 确认 source = "test"
```

如果 `/etc/robot/robotd.toml` 里根本没有 `[media]` 段（本套件的 profile 就没有），直接加上：

```bash
sudo tee -a /etc/robot/robotd.toml >/dev/null <<'TOML'

[media]
source = "test"
TOML
```

### 10.4 启用 `mediad` 并打开页面

```bash
sudo systemctl enable --now mediad.service
systemctl is-active mediad            # active
sudo journalctl -u mediad -n 20 --no-pager
```

浏览器打开：

```
http://192.168.3.182:8443/
```

页面上应该看到测试图案，并且能操作机器人（`init` / `enable` / 走路）。日志面板里能看到
`video 640x360, camera mounted …` 之类的握手信息。

### 10.5 验收

```bash
# 页面能被取到（<title> 里有 microduck 字样）
curl -s http://127.0.0.1:8443/ | head -5

# 端口在监听
ss -lntp | grep 8443

# 管线起来了（有 producer）
sudo journalctl -u mediad -b -q | grep -iE 'producer|webrtcsink|pipeline|error'
```

### 10.6 局域网 vs 外网

| 场景 | 怎么用 | 需要什么 |
|---|---|---|
| 同一个局域网 | 直接开 `http://<板子IP>:8443/` | 什么都不用配 |
| 从外网 | 用公网那一份页面（`?mode=remote`），走 rendezvous + TURN | HF 账号与 token、`mediad` 的 relay 注册 |

页面自己判断：**由机器人 serve 的页面走 `ws://`，从别处（https）打开的页面只能走 rendezvous**。
两者对机器人侧的要求一样——`mediad` 必须在跑。

### 10.7 摄像头（可选）

真要接摄像头（IMX219 等）时，除了上面三层还要：

- 摄像头 module 与 ribbon 接好，`v4l2-ctl --list-devices` 能看到；
- `[media] source = "camera"`；
- `setup-gstreamer.sh` 的体检里 `v4l2src` / `v4l2h264enc` 在。

摄像头**不是**网页遥控的前提，只是让画面变成真实画面。

---

## 11. 升级、回滚、卸载

### 11.1 再装一次新包

同样的步骤即可：解包到 `~/duck-bundle`，`sudo ./install.sh`。它会：

- 装到新的 `bundle-<新版本>/` 并把 `current` 指过去；
- **重启**它启用的 unit，所以 `robotctl version` 不会出现"一半新一半旧"；
- `/etc/robot/robotd.toml` 若已存在，**保留不动**（会提示这次的 profile 在哪，供你自己比对）。

### 11.2 回滚

```bash
ls /opt/robot/daemon/
sudo ln -sfn /opt/robot/daemon/bundle-<旧版本> /opt/robot/daemon/current
sudo systemctl restart robotd configd
```

### 11.3 卸载

```bash
sudo ~/duck-bundle/uninstall.sh            # 停服、摘掉 current，保留配置与策略
sudo ~/duck-bundle/uninstall.sh --purge    # 连版本目录一起删
```

它**不删** `/etc/robot/robotd.toml` 与 `/opt/robot/policies`：那是标定值和训练好的权重。

### 11.4 装好之后不要再用手工包升级

首次必须用 tar.gz（板子从零开始，没有 updater、没有信任公钥）。之后应该切换到：

```bash
./scripts/dev-push.sh user@<板子IP>
```

它带签名、带健康检查、失败自动回滚；手工包这三样都没有，装坏一次就得 ssh 上去修。

---

## 12. 排障速查（空板 + 刚装完这段）

| 现象 | 原因 | 处理 |
|---|---|---|
| `robotd` 起不来，日志 `No such file or directory` (`/dev/ttyS2`) | 装了没重启；或 `overlay_prefix` 还是 `rk35xx` | `grep -E '^(overlays\|overlay_prefix\|console)=' /boot/armbianEnv.txt` 三行都得对；`sudo reboot` |
| `robotd` 起来但 15 个舵机全不在 | 板子没接舵机 / 没开舵机电源 | 空板就是这样，见 §0 |
| `robotctl version` 里 robotd 报旧 revision | 旧进程还在跑 | `sudo systemctl restart robotd configd`；新版安装器已自动重启 |
| `robotctl health` 报 `imu not ready` | 没接 IMU 模块 | 空板正常，见 §0 |
| 装完串口调试口没反应 | 预期行为：`uart2-m0` 把 UART2 给了舵机 | 见 §9 |
| `warning: mediad cannot start ...` | minimal 镜像没 GStreamer | 只影响网页/摄像头。见 §10，不影响走路 |
| `sudo` 在非交互 ssh 里报 `a password is required` | 没有 tty | `ssh -t user@板子 'sudo ...'` |

---

## 13. 命令速查

```bash
# ── 编译机 ────────────────────────────────────────────────
cd ~/dev/microduck
./radxazero3w_install/build/01-toolchain.sh --check
CARGO_BUILD_JOBS=1 ./radxazero3w_install/build/02-make-package.sh
#   产物: radxazero3w_install/bundle/microduck-bundle-*.tar.gz

# ── 板子（装）──────────────────────────────────────────────
mkdir -p ~/duck-bundle && tar xzf microduck-bundle-*.tar.gz -C ~/duck-bundle
cd ~/duck-bundle && sudo ./install.sh --dry-run && sudo ./install.sh
sudo reboot

# ── 板子（验收）────────────────────────────────────────────
sh ~/duck-bundle/status.sh
ls -l /dev/ttyS2
sudo fuser -v /dev/ttyS2
systemctl is-enabled robotd configd; systemctl is-active robotd configd
robotctl version
sudo journalctl -u robotd -b -q | grep -E 'opening the servo bus|body IMU'
robotctl health

# ── 板子（救砖通道）────────────────────────────────────────
sudo ~/rescue/setup-console.sh --no-uart
sudo ~/rescue/setup-console.sh --status
```

---

## 14. 相关文档

| 主题 | 文档 |
|---|---|
| 电源、保险、共地、HAT 与舵机的接线、线序 1↔3 | [01-整机接线.md](01-整机接线.md) |
| 舵机改 ID / 开保护 / 方向 / 中位校准 / Kd 必须为 0 | [02-舵机-配置与校准.md](02-舵机-配置与校准.md) |
| 身体 IMU（总线 ID 200）装哪朝哪、`mount`、三姿态 | [03-IMU-安装与朝向.md](03-IMU-安装与朝向.md) |
| `robotd.toml` 汇总、总验收清单 | [04-板端安装与验收.md](04-板端安装与验收.md) |
| 无 IP / 无 HDMI 时怎么进去 | [06-RadxaZero3W-调试控制台.md](06-RadxaZero3W-调试控制台.md) |
| 能走的那一版全套配置 + 复制到第二台的顺序 | [本机配置-2026-12-08.md](本机配置-2026-12-08.md) |