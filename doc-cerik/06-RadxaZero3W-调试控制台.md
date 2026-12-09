# 06 Radxa Zero 3W 调试控制台：UART3（40 pin 的 3/5）+ USB-C 串口

> ⚠ **装机套件没有跟到本仓库。** 本文里的 `radxazero3w_install/`（`build/`、`rescue/`、`deploy.sh`、`pack.sh`）留在旧仓库 `E:\Work\Microduck\microduck`。本仓库的装机路径是上游的 [`scripts/provision.sh`](../scripts/provision.sh)、[`scripts/install.sh`](../scripts/install.sh)、[`scripts/setup-board.sh`](../scripts/setup-board.sh) 和 `cargo xtask package`；这台机器要的那份配置是 [`deploy/profiles/radxa-hd1910.toml`](../deploy/profiles/radxa-hd1910.toml)。下面按旧套件写的步骤仍然说明了板子要满足什么，只是命令不再逐字对应。


> 目标板：Radxa ZERO 3W（RK3566，aarch64）
> 系统：Armbian 26.8.1 trixie（Debian 13），内核 `6.1.115-vendor-rk35xx`
> 编译机：与本机无关——本文全部操作都在板子上完成，不需要编译
> 验证时间：2026-11-24，板子 `192.168.3.182`（`user`/`user`，`root`/`root`）
> 结论：两条通道都已实机打通，PC 侧实测出现 `COM12` 并能登录

---

## 0. 为什么需要这个东西

microduck 把 **UART2 让给了舵机总线**（`overlays=uart2-m0`，引脚 GPIO0_D0/D1），因为一个 UART
不能同时是控制台和电机总线：

| 争用者 | 后果 |
|---|---|
| 登录 getty | 它会**读**这个口，把舵机回包吃掉 → 所有舵机都像没接 |
| 内核 console | `console=both` 展开成 `console=ttyS2,1500000`，printk 以 1.5 Mbps 打进 1 Mbps 的舵机事务 → 偶发丢包 |
| Rockchip FIQ debugger | 默认占着 UART2，`/dev/ttyS2` 根本不存在，设备叫 `/dev/ttyFIQ0` |

于是无头机器人一旦换了局域网、不知道 IP、又没有 HDMI，就彻底进不去——只能拆板子。

这里给出两条**互不干扰**的通道，都不占用舵机总线：

| 通道 | 物理连接 | 需要什么 | 实测状态 |
|---|---|---|---|
| **UART3-M0** | 40 pin 的 pin 3（板 RX）/ pin 5（板 TX）/ pin 6（GND） | 一个 3.3 V 的 USB-TTL | 板侧全绿；物理引线需你自己插（本机手头没有该适配器） |
| **USB-C 串口** | 板子的 USB-C 口 ↔ PC 的 USB | 一根**数据**线 | **完整实测**：Windows 出现 `COM12`，115200 登录成功 |

两条可以同时启用。USB 那条的最大价值是：**它不依赖 IP、不依赖 HDMI、不依赖任何引脚**，
插上线就有登录提示。

---

## 1. 总览：要改的四个地方

```
/boot/armbianEnv.txt
  overlay_prefix=rk35xx   →  rk3568           ① 否则 overlay 名字对不上，静默无效
  overlays=               →  uart3-m0 dwc3-peripheral   ② 开 UART3；把 USB-C 从 host 改成 device
  console=both            →  display          ③ 内核别再往 UART2 打日志
  extraargs=              →  ... console=ttyS3,115200n8   ④ 让 ttyS3 既有 printk 又有 getty
```

第 ④ 条之所以能自动得到登录提示，是因为 systemd 的 `serial-getty-generator` 会扫
`/proc/cmdline` 里的 `console=`，为每个串口 console 自动生成 `serial-getty@ttySx.service`。

对应的内核事实（可在板子上自己核对）：

```
$ cat /proc/device-tree/serial@fe670000/status     # UART3 节点
okay
$ dmesg | grep fe670000
fe670000.serial: ttyS3 at MMIO 0xfe670000 (irq = 34, base_baud = 1500000) is a 16550A
printk: console [ttyS3] enabled
```

---

## 2. 引脚与接线（UART3-M0）

Armbian 里那个 overlay 自己就写了答案：

```
$ strings /boot/dtb/rockchip/overlay/rk3568-uart3-m0.dtbo | grep -E 'Pin|pin|GPIO'
GPIO1_A0
GPIO1_A1
On Radxa ROCK 3A <= v1.2 this RX pin 3 & TX pin 5.
...
Radxa ZERO 3 this is RX pin 3 & TX pin 5.
```

即：**pin 3 = 板子的 RX（GPIO1_A0），pin 5 = 板子的 TX（GPIO1_A1）**。
内核里能直接看到这两个脚被 mux 成 uart3：

```
$ sudo grep -E 'pin (32|33) ' /sys/kernel/debug/pinctrl/*/pinmux-pins
pin 32 (gpio1-0): fe670000.serial ... function uart3 group uart3m0-xfer
pin 33 (gpio1-1): fe670000.serial ... function uart3 group uart3m0-xfer
```

### 接线（交叉）

| USB-TTL | 板子 | 说明 |
|---|---|---|
| TX | pin 3 | 板子的 RX |
| RX | pin 5 | 板子的 TX |
| GND | pin 6（或任意 GND：9/14/20/25/30/34/39） | **必须共地** |
| VCC / 5V | **不接** | 板子自己供电，别从 TTL 取电 |

### 三条硬性注意事项

1. **电平必须是 3.3 V**。Zero 3W 的 40 pin 是 3.3 V 逻辑；5 V 的 TTL 会打坏 GPIO。
   常见 CH340/CP2102 模块有 3.3V/5V 跳线，选 3.3V。
2. **不要和 HAT 的舵机线同时接**。`uart2-m0` 用的是 GPIO0_D0/D1，与 pin 3/5 不是同一对脚，
   所以 UART3 与舵机总线不冲突；但**同一个 UART3 上不能同时接 USB-TTL 和别的东西**。
3. 串口参数 **115200 8N1，无流控**。

---

## 3. 从一台全新系统开始：完整步骤

以下命令都在**板子上**执行（第一次用 ssh 或 HDMI 进去）。假设仓库里已经有
`radxazero3w_install/rescue/`。

### 3.1 把工具拷到板上

在编译机上：

```bash
cd ~/dev/microduck
scp -r radxazero3w_install/rescue user@192.168.3.182:~/rescue
```

板子上确认：

```bash
ls -l ~/rescue
# usb-gadget-acm  usb-console.service  install-rescue.sh  setup-console.sh
```

### 3.2 先空跑看它要改什么

```bash
cd ~/rescue
sudo ./setup-console.sh --dry-run
```

输出（实测）：

```
==> device tree overlays
    would edit /boot/armbianEnv.txt: overlay_prefix, overlays, console, extraargs
    would run: sed -i s/^overlay_prefix=rk35xx$/overlay_prefix=rk3568/ /boot/armbianEnv.txt
    would run: sh -c printf 'overlays=uart3-m0 dwc3-peripheral\n' >> /boot/armbianEnv.txt
    would run: sed -i s/^console=both$/console=display/ /boot/armbianEnv.txt
    would run: sed -i s/^console=serial$/console=display/ /boot/armbianEnv.txt
    would run: sed -i s|^extraargs=\(.*\)$|extraargs=\1 console=ttyS3,115200n8| /boot/armbianEnv.txt
    would run: install -m 755 /home/user/rescue/usb-gadget-acm /usr/local/sbin/usb-gadget-acm
    would run: install -m 644 /home/user/rescue/usb-console.service /etc/systemd/system/usb-console.service
```

### 3.3 真装

```bash
sudo ./setup-console.sh
```

它会备份 `/boot/armbianEnv.txt` 到 `armbianEnv.txt.before-console`，然后写四个地方，
并把 USB 串口装成 `usb-console.service`（开机自启）。

可选变体：

| 命令 | 效果 |
|---|---|
| `sudo ./setup-console.sh` | UART3（pin 3/5）+ USB-C |
| `sudo ./setup-console.sh --uart5` | UART5（pin 32/33）+ USB-C，**不占 HAT 的 I2C**，见 §5 |
| `sudo ./setup-console.sh --no-uart` | 只要 USB-C |
| `sudo ./setup-console.sh --no-usb` | 只要 UART3 |

### 3.4 重启（必须）

```bash
sudo reboot
```

设备树是 bootloader 阶段读的，**不重启不生效**。

### 3.5 板侧自检

```bash
sudo ~/rescue/setup-console.sh --status
```

实测输出（这就是"成功"的样子）：

```
armbianEnv             /boot/armbianEnv.txt
  console=display
  extraargs=cma=256M console=ttyS3,115200n8
  overlay_prefix=rk3568
  overlays=uart3-m0 dwc3-peripheral
kernel cmdline         root=UUID=... console=tty1 ... console=ttyS3,115200n8 ...
/dev/ttyS2             absent              ← 还没开舵机总线，正常
/dev/ttyS3             present, held by: 820      ← agetty 占着
/dev/ttyS5             absent
/dev/ttyGS0            present, held by: 1626     ← USB 串口的 agetty
UDC                    fcc00000.usb
UDC state              configured          ← 关键：主机接受了这个设备
usb-console            enabled / active
gadget vid:pid         0x1d6b/0x0104
gadget class           0x02 (0x02 = serial)
```

`UDC state` 的含义（这是判断 USB 通道好坏的**唯一客观指标**）：

| 值 | 含义 |
|---|---|
| `not attached` | 线没插，或者插的是纯充电线 / 充电器 |
| `addressed` | 主机给了地址但没配置 → **描述符有问题**，PC 上会显示黄色感叹号或什么都没有 |
| `configured` | 主机接受了配置 → PC 上应该出现串口 |

---

## 4. 电脑侧验证（Windows 实测）

### 4.1 找到串口

USB-C 数据线插上 PC，然后：

```powershell
[System.IO.Ports.SerialPort]::GetPortNames()
```

实测结果：

```
COM12
```

设备管理器里对应：

```
USB Serial Device (COM12)
   USB\VID_1D6B&PID_0104\80785DACABE2A820
```

- `VID_1D6B&PID_0104` = Linux Foundation 的 CDC-ACM 组合设备，Windows 自带 `usbser.sys`，
  **不需要装任何驱动**。
- 名字是 `USB Serial Device`，不是 `microduck rescue console`——Windows 10/11 用 inf 里的
  通用名字，不读 product string。认它靠 VID/PID 或串口序号（末尾那串是板子的 SoC serial）。
- COM 号是系统分配的，插别的口可能变成 COM13、COM14。

### 4.2 登录

任意串口工具，**115200 8N1、无流控**。测过的线路：

```
Armbian 26.8.1 Trixie ttyGS0

radxa-zero3 login: user
Password:

 v26.8.1 for Radxa ZERO 3 running Armbian Linux 6.1.115-vendor-rk35xx
 IPv4:  (LAN) 192.168.3.182 (WAN) 223.167.246.48
 ...
user@radxa-zero3:~$ id
uid=1000(user) gid=1000(user) groups=1000(user),5(tty),6(disk),20(dialout),27(sudo),...
user@radxa-zero3:~$ exit
logout
```

注意提示符里的 **`ttyGS0`**——这就是"我确实是从 USB 口进来的"的证据。

工具选择：

| 系统 | 打开方式 |
|---|---|
| Windows | PuTTY / MobaXterm / `mode COM12:115200,n,8,1` + `copy con COM12`；或 PowerShell 里 `New-Object System.IO.Ports.SerialPort 'COM12',115200,'None',8,'One'` |
| Linux | `screen /dev/ttyACM0 115200`、`cu`、`minicom` |
| macOS | `screen /dev/tty.usbmodem* 115200` |

### 4.3 重启后仍然有效（实测）

板子 `sudo reboot`，等约 60 秒，PC 上 `COM12` 自动回来，登录照旧。
`usb-console.service` 是 `enabled`，`UDC state` 自动回到 `configured`。

---

## 5. 两个 UART 二选一：pin 3/5（UART3）还是 pin 32/33（UART5）

**这是本文最需要你决定的一件事。**

40 pin 上的 pin 3/5 在官方 RPI Robot HAT 上**同时是 I2C3**（仓库里 `deploy/audio/i2c3-pihat.dts`
写得很清楚）。而 RK3566 的 UART3-M0 也用这两个脚。二者**互斥**：

| 选择 | 得到 | 失去 |
|---|---|---|
| `--uart3`（默认，pin 3/5） | 调试串口在 pin 3/5 | HAT 的 **I2C3**：TLV320AIC3104 音频编解码（叫声）、VL53L5CX ToF、板上 BMI088（本项目不用 IMU 芯片，IMU 在舵机总线上） |
| `--uart5`（pin 32/33） | 调试串口在 pin 32/33，**不冲突** | 该两脚若被 HAT 占用则不可用（本项目未使用） |
| `--no-uart` | 只用 USB-C 串口，**一个引脚都不占** | 需要一个 USB-C 数据口 |

所以：

- **只是要能进系统 / 排查** → 直接用 **USB-C**（`--no-uart`），零引脚代价。
- **要接 USB-TTL 看内核启动日志**（USB 口做不到） → 用 UART。此时优先 `--uart5`（pin 32/33），
  除非你确认不需要 HAT 的音频/ToF。
- `--uart3` 适合"纯调试、暂不装 HAT"的阶段。

`--uart5` 的接线与 cmdline 差异：

| | UART3（默认） | UART5（`--uart5`） |
|---|---|---|
| overlay | `uart3-m0` | `uart5-m1` |
| 板 RX | pin 3 | pin 33 |
| 板 TX | pin 5 | pin 32 |
| GND | pin 6 | pin 6 |
| 设备 | `/dev/ttyS3` | `/dev/ttyS5` |
| cmdline | `console=ttyS3,115200n8` | `console=ttyS5,115200n8` |

> `--uart5` 这条路径**没有做物理实测**（本机没有 USB-TTL 去接 32/33）。overlay 的
> metadata 明确写了 "Radxa ZERO 3 this is TX pin 32 and RX pin 33"，板侧 `/dev/ttyS5` 会出现、
> getty 会起，但引线电平需要你量一次。

---

## 6. 与机器人部署的关系

- 机器人的舵机总线是 **UART2**（`uart2-m0`，GPIO0_D0/D1 = pin 8/10 那一对 HAT 接口）。
  它与 UART3/UART5 都不冲突，**三件事可以同时存在**：
  `overlays=uart2-m0 uart3-m0 dwc3-peripheral`。
- 部署包里的 `install.sh` 只动 `console=`、`uart2-m0`、`serial-getty@ttyS2`、`serial-getty@ttyFIQ0`，
  **不会碰 ttyS3/ttyS5 和 `usb-console.service`**。所以先装控制台、后装机器人，控制台仍在。
- 反过来，先装机器人再补控制台也没问题：`setup-console.sh` 只往 `overlays=` **追加**，不删除。
- 装好机器人后开机自检时，`--status` 里 `/dev/ttyS2` 应该变成 `present, held by: <robotd pid>`。

---

## 7. 故障对照（都是这次实测中真踩到的）

### 7.1 USB：PC 上什么都没有出现

九个里有八个是这个原因：**USB-C 口还在 host 模式**。

```
$ tr -d '\0' < /proc/device-tree/usbdrd/usb@fcc00000/dr_mode
otg
```

vendor DTB 里 `dr_mode = "otg"`，没有硬件 ID 线判断时它偏 host，gadget 绑上去也不会枚举——
PC 上连"未知设备"都不会出现。修法就是 overlay `dwc3-peripheral`（本文脚本已包含）。
验证：

```
$ dmesg | grep 'device reset'      # 有枚举尝试
$ cat /sys/class/udc/fcc00000.usb/state
configured
```

### 7.2 USB：Windows 显示 `USB\VID_0000&PID_0000`，"该设备无法启动（代码 10）"

描述符没写进去。configfs 的属性文件**不能**用 `test -s` 判断"是否已设置"——它对任何
configfs 属性都返回 stat 大小 4096，于是 `[ -s idVendor ] || echo 0x1d6b > idVendor`
这类写法永远不执行，`idVendor` 停在 `0x0000`，主机会枚举到一个"说不清自己是谁"的设备。

检查：

```bash
cd /sys/kernel/config/usb_gadget/microduck
cat idVendor idProduct bDeviceClass     # 必须 0x1d6b / 0x0104 / 0x02
```

修：`usb-gadget-acm` 里的描述符现在是**无条件写入**的，`systemctl restart usb-console`
即可。

### 7.3 改了描述符但 PC 还是老样子

两个原因叠加：

1. **解绑没生效**。`printf '' > UDC` 是**零字节写入**，configfs 的 store 根本不会被调用，
   于是看起来 rc=0 但 gadget 仍绑着；随后重绑报 `printf: I/O error`。
   必须写一个**换行**：`printf '\n' > UDC`。（脚本已改成这样。）
2. Windows 对失败过的设备节点会缓存。干净的重新枚举会新建节点；如果还是旧的坏节点，
   **把 USB 线拔掉再插**（或换个口）一次。

### 7.4 `usb-console` 是 active，但串口写不进去（写入超时）

`ttyGS0` 上没有读者。重绑 UDC 会**销毁并重建** `/dev/ttyGS0`，原来的 agetty 就挂了。
`systemctl restart usb-console` 会重跑 `ExecStartPre` 并重新拉起 agetty：

```bash
sudo systemctl restart usb-console
sudo fuser -v /dev/ttyGS0        # 应看到 root ... agetty
```

### 7.5 UART3：`/dev/ttyS3` 不存在

按顺序看：

```bash
grep -E '^(overlays|overlay_prefix|console|extraargs)=' /boot/armbianEnv.txt
#   overlay_prefix=rk3568         ← 写成 rk35xx 就找不到 rk3568-uart3-m0.dtbo，静默失败
#   overlays=uart3-m0 ...         ← 少这个词就没有 ttyS3
ls /boot/dtb/rockchip/overlay/rk3568-uart3-m0.dtbo
cat /proc/device-tree/serial@fe670000/status    # 必须是 okay
```

**最常见的一处**：`overlay_prefix` 还是 `rk35xx`。Armbian 默认就是它，而镜像里的 overlay
叫 `rk3568-*`，前缀不对就一个都加载不上，而且**启动照常成功**。

### 7.6 UART3：有 `/dev/ttyS3`，但串口上看不到东西

```bash
cat /proc/tty/driver/serial | sed -n '2,5p'
# 3: uart:16550A mmio:0xFE670000 irq:34 tx:16857 rx:0 RTS|DTR
```

`tx` 一直在涨说明内核在发；`rx: 0` 说明**板子一个字节都没收到**——那就是接线问题：

| 现象 | 原因 |
|---|---|
| rx 不涨 | TX/RX 没交叉（你接成 TX→TX 了） |
| rx 不涨 | 忘了共地（GND 没接） |
| 乱码 | 波特率不对（本文统一 115200），或用了 5 V 电平 |
| 只有上电一瞬间有字符 | 正常：那时是 U-Boot 在打，内核接管后按 `console=ttyS3` 继续 |

### 7.7 串口登录后提示 `setlocale: LC_CTYPE: cannot change locale (en_US.UTF-8)`

Armbian minimal 没生成 `en_US.UTF-8`。不影响使用，想清掉：

```bash
sudo locale-gen en_US.UTF-8
```

---

## 8. 命令速查

```bash
# ── 装（板子上，只需一次）─────────────────────────────────────
cd ~/rescue
sudo ./setup-console.sh --dry-run          # 看要改什么
sudo ./setup-console.sh                    # UART3(pin3/5) + USB-C
sudo ./setup-console.sh --uart5            # UART5(pin32/33) + USB-C
sudo ./setup-console.sh --no-uart          # 只要 USB-C（零引脚代价）
sudo reboot

# ── 查 ───────────────────────────────────────────────────────
sudo ./setup-console.sh --status

# ── USB 通道单独排查 ─────────────────────────────────────────
cat /sys/class/udc/*/state                 # configured = 好
sudo systemctl restart usb-console
sudo fuser -v /dev/ttyGS0                  # 应有 agetty
cd /sys/kernel/config/usb_gadget/microduck && cat idVendor idProduct bDeviceClass

# ── UART 通道单独排查 ────────────────────────────────────────
ls -l /dev/ttyS3
sudo fuser -v /dev/ttyS3
sudo grep -E 'pin (32|33) ' /sys/kernel/debug/pinctrl/*/pinmux-pins
cat /proc/tty/driver/serial | sed -n '2,5p'   # 看 tx/rx 计数

# ── 撤销 ─────────────────────────────────────────────────────
sudo cp /boot/armbianEnv.txt.before-console /boot/armbianEnv.txt
sudo systemctl disable --now usb-console.service
sudo rm -f /etc/systemd/system/usb-console.service /usr/local/sbin/usb-gadget-acm
sudo reboot
```

---

## 9. 涉及的文件

| 文件 | 作用 |
|---|---|
| `radxazero3w_install/rescue/setup-console.sh` | 本文的主入口：改设备树、装服务、`--status` 体检 |
| `radxazero3w_install/rescue/usb-gadget-acm` | 用 configfs 建 CDC-ACM 串口函数并绑定 UDC（幂等，可反复跑） |
| `radxazero3w_install/rescue/usb-console.service` | 开机建 gadget，并在 `/dev/ttyGS0` 上跑 agetty |
| `radxazero3w_install/rescue/install-rescue.sh` | 只做 USB 那一半的旧入口（保留，等价于 `--no-uart`） |

---

## 10. 一句话总结

**USB-C 口当串口是"零条件"的救砖通道**（不占任何引脚，插线即得 COM 口），
**UART3/UART5 是"能看见内核启动"的调试通道**（需要 3.3 V USB-TTL，且 UART3 会占掉 HAT 的 I2C3）。
两者都已在本机实测：`/dev/ttyS3` 有 printk 有 getty，Windows 上 `COM12` 能登录，
重启后自动恢复。