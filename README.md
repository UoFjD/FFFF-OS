# FFFF-OS

FFFF-OS 是一套面向 **E-ELEMENTS EDK-A7-Minisys-IV3.2-100T**（Artix-7 `XC7A100T-1FGG484C`）与 QEMU `virt` 双平台的 RV64 软硬件协同项目：在 FPGA 上实现单核 **RV64GCB + Zicond** 处理器与自研 SoC，在其上运行 Rust `no_std` 单体宏内核、原生用户态 ABI 与用户态 SDK，并通过离线二进制翻译（AOT）运行 Factorio 2.1.24 ARM64 Headless 服务端。仓库包含源码与构建/验证工具；大型二进制资产（Factorio 数据/翻译归档、SPEC2017 数据与二进制、板级 bitstream/Flash 镜像）不随公开 Git 仓库分发，需单独准备并放置到本地 `assets/`。所有构建产物均位于被忽略的 `build/` 目录。

## 1. 项目能力与设计边界

FFFF-OS 的“操作系统”不是 Linux 发行版或内核移植，而是一套从硬件平台、启动链、内核、ABI 到用户程序的纵向自研栈：

- **Rust 轻量级宏内核**：`no_std`、`no_main`，运行在 Sv39 上半区；提供物理页分配、VMA/文件后备、进程/线程、信号、FD/pipe、可等待事件、抢占调度、RamOverlay、PageFS 远程文件系统、IPv4 协议栈、串口 Shell 和内置服务任务。
- **关键用户态 SDK**：`tools/userland-sdk/` 提供 `build-app`、`pack-ext2`、`qemu-run`、`board-run`，可用 Rust `no_std`、freestanding C 或 C++ 编写原生程序，生成可在 QEMU 或实板运行的程序镜像。
- **原生静态链接模型**：FFFF-OS 当前只加载 **静态 `ET_EXEC` ELF（RV64GCB，lp64d）**。内核和 SDK 均不实现 PIE、动态链接器、共享库加载或运行期重定位；SDK 链接脚本把程序固定在 `0x400000`，编译参数包含 `-static -no-pie -nostdlib`。因此推荐并默认要求用户程序静态链接；可选 `musl_adapter.c` 只用于对接外部已准备的静态 musl 归档，不引入动态加载。Factorio 的 ARM64 PIE 在构建期由 AOT 编译器翻译为固定地址的 RV64 映像，不属于运行期动态加载。
- **可复现的门禁体系**：从配置生成、离线单测、主机模拟测试到 M0–M3 的 QEMU 门禁、实板 M2/M3 流程和 Flash 写入验证，均有独立入口；资产包内容与哈希由项目资产包单独校验。

### 四层结构总览

| 层次 | 主要位置 | 组成与职责 |
|---|---|---|
| **软件层** | `user/`、`tools/userland-sdk/`、`aot/` | Shell 与原生用户程序、原生 ABI、静态链接 SDK、AOT 运行时与 Factorio 工作负载、SPEC CPU 2017 531 修改版评估材料 |
| **OS 层** | `os/`、`abi/`、`tools/pagefs/`（主机侧） | Rust 内核、单源 syscall ABI、Sv39 内存管理、VMA/缺页/回收、调度/同步/信号、PageFS VFS、TCP/UDP/IPv4、驱动与 Shell |
| **固件/启动层** | `os/src/arch/`、`tools/build_bootinfo.py`、`tools/build_ffsp.py`、`rtl/spi-boot/` | M-mode 启动与陷阱/地址转换辅助、`BootInfo` 契约与双平台发现、FFSP v1 镜像打包、Artix-7 `spi_autoboot_a7` 硬件冷启动与 JTAG 旁路 |
| **硬件层** | `rtl/`、`config/minisys.yaml` | NaxRiscv 处理器配置、MinisysSoC、TileLink/AXI4/DDR3 MIG、CLINT/PLIC/UART/SysCtrl、RMII LAN8720A 以太网与 MTU 1500 队列、FPGA bitstream/Flash 刷写器 |

## 2. 分层架构

### 2.1 软件层：用户程序、SDK 与工作负载

- **原生用户程序**：`user/` 包含 M0–M2 门禁使用的 `hello`、`m2_test`、`vm_test`、`pipe_test`、`proc_test`、`sync_test`、`fault_test`、`fp_race`、`pseudo_test`、`abi_test` 等，统一通过 `abi/ffff_abi.json` 生成的 ABI 定义提供系统调用。
- **Shell 与运行时**：内核内置串口 Shell，支持 `help`、`history`、`ls`、`cat`、`write`、`mkdir`、`rm`、`mv`、`cd`、`pwd`、`echo`、`export`、`source`、`wait`、`kill`、`stop`、`shutdown`、`ps`、`free`、`net`、`run` 等命令；`user/` 与 Shell 共同构成通用 OS 的最小展示闭环。
- **用户态 SDK**：`tools/userland-sdk/` 是离线原生 ABI SDK，不依赖 Linux libc 或下载器。它统一处理编译器调用、ABI 生成、受限 ext2 打包、QEMU 系统态运行和实板 handoff 守卫。SDK 的用户程序与内核共享同一份 ABI 生成结果，避免手工复制系统调用号和错误码。
- **AOT 与工作负载**：`aot/` 将 ARM64 Headless Factorio 2.1.24 离线翻译为 RV64 代码并生成 `pie-meta.bin`、`pie-code.bin`、`pie-fp-signals.bin` 与 guest 段页文件；`aot/runtime-native/` 是运行在 FFFF-OS 上的 Rust/汇编/freestanding C 运行时 `aot_runner`。Factorio 与 SPEC CPU 2017 531（`deepsjeng_r`）所需源码、数据集、翻译归档与二进制作为外部资产包提供，不随公开仓库分发；本地放置方式与文件校验由项目资产包另行提供。
- **静态链接约束**：当前不支持 PIE、`.dynamic`/`.interp`、共享库 DFS、PLT 延迟绑定或 `mmap` 匿名代码加载；SDK 的 `build-app` 会检查产物必须为静态 `ET_EXEC`。这是为了把有限精力集中在确定性地址映射、缺页语义和 AOT 导入分派上，同时降低 512 MiB 环境下的运行时复杂度。

### 2.2 OS 层：Rust 单体宏内核

- `os/` 使用 `riscv64imac-unknown-none-elf` 编译，M-mode 与 S-mode 内核本体禁用硬件浮点指令（门禁会审计机器码），用户程序与 AOT 运行时使用 `riscv64gc-unknown-none-elf` / lp64d。
- 内核按模块划分：`arch/`（M-mode 启动、陷阱、Sv39 CSR、上下文切换、FP 上下文）、`mm/`（Buddy、slab/heap、Sv39 页表、VMA/后备、OOM/记账、缓存预算）、`task/`（任务/进程/线程/调度）、`sync/`（可等待事件与等待队列）、`fs/`（OverlayFS、RamOverlay、PageFS 客户端、文件对象/FD/pipe、pseudo 文件）、`drivers/`（PLIC、UART、VirtIO-Net、Minisys Ethernet）、`net/`（IPv4 TCP/UDP/ICMP、QoS、`netd`）、`shell/`、`syscall.rs`。
- `/rw` 是唯一可写文件树。M2/M3 使用 PageFS 客户端把文件页和元数据请求交给主机侧 PageFS 服务；挂载失败时明确进入 `PageFS DEGRADED`，不会静默退回 RamOverlay。

### 2.3 固件/启动层：M-mode、BootInfo 与 FFSP

- **M-mode 启动与最小机器层**：`os/src/arch/mboot.rs` 提供机器态栈、`mtvec`、PMP 探测、异常委托、机器定时器到 S-mode `STIP` 的转发、不可委托异常的合成注入、用户非对齐访问软件模拟，以及极简 S-ecall（设置定时器、输出字符、停机）。不依赖 OpenSBI 或 Linux BootROM。
- **`BootInfo` 契约**：内核启动时按固定顺序发现只读启动信息：QEMU DTB 魔数 → `a1` 中的 `FFBI` → 固定物理地址 `0x801FF000` 的 `bootinfo.bin`；任何非法/缺失都停机报错，只有显式启用 `debug-default-bootinfo` 调试构建才允许使用编译期 Minisys 默认值并打标记。
- **FFSP v1 与硬件冷启动**：`tools/build_ffsp.py` 生成带头部与逐分区 IEEE CRC32 的 FFSP 镜像；`rtl/spi-boot/spi_autoboot_a7.sv` 在 DDR3 MIG 校准完成前保持 CPU 复位，通过 `STARTUPE2` + 3 字节 `0x03` SPI 读将 `ffff_os` 与 `bootinfo` 分区写入 DDR，全部 CRC 通过后才释放 CPU；`jtag_override` 提供开发期旁路。`tools/flash/` 提供基于自定义串口 Flash 写入 bitstream 的写入、校验和冷启动观察脚本。
- **平台一致性**：QEMU `virt` 与实板共用同一复位入口 `0x80000000`、同一 `BootInfo`、同一 Sv39/特权契约和同一 Rust 内核；差异由硬件描述与驱动探测隔离。

### 2.4 硬件层：处理器、SoC 与板级系统

- **板卡基线**：EDK-A7-Minisys-IV3.2-100T，`XC7A100T-1FGG484C`，512 MiB DDR3（`MT41K256M16HA-125:E`），100 MHz 输入晶振，经 MMCM/MIG UI 得到 90.909 MHz CPU/CLINT/以太网适配时钟；24 位 LED、UART、QSPI Flash、LAN8720A RMII PHY。
- **处理器**：单核双发射乱序 NaxRiscv，`RV64GCB + Zicond`（含 Zba/Zbb/Zbs），M/S/U 特权级、Sv39、32 位物理地址，ROB 32 / LQ 8 / SQ 8 / dispatch 16；默认 `64 KiB / 16-way` L1 I/D，非一致性、L2 关闭、外置 SRAM AOT 查表关闭、`withDistributedRam=true`。VIPT 硬约束要求 `cacheSize / ways <= 4 KiB`，避免虚拟索引物理标记在非一致映射下静默损坏。
- **SoC 与存储/网络**：脉冲突发 `TileLink` 主干，64 位 CLINT、PLIC、16550 UART、SysCtrl、`Axi4Bridge` 到 Vivado 7-Series MIG DDR3；以太网为 50 MHz RMII LAN8720A，集成 MAC/CRC/RX checksum/MDIO 与 MTU 1500 的 8 槽双向包队列（每方向 8×2048 B）。地址映射固定为 `0x80000000..0x9FFFFFFF` 主存、`0x02000000` CLINT、`0x0C000000` PLIC、`0x10000000` UART、`0x10010000` Ethernet、`0x10020000` SysCtrl。
- **双平台网络**：实板使用 `eth_minisys_top` MMIO 驱动；QEMU 使用 Modern `virtio-net` MMIO v2。内核通过统一 `PacketDevice` 边界屏蔽设备差异。
- **预构建硬件资产**：第一套 baseline 与第二套 `aotlookup` bitstream/ltx、Flash 刷写器与 FFSP 镜像作为外部资产包提供；源码重建由 `tools/vivado/` 脚本完成。
- **AOT 查表指令硬件插件**：`rtl/naxriscv/src/main/scala/naxriscv/execute/NaxAotLookupPlugin.scala` 实现两路 512 项组相联 PC 表、CUSTOM-0 lookup/fill/flush 与 MMU/SATP 失效联动；`MinisysCore`/`MinisysSoC` 消费生成的 `MinisysGeneratedConfig.withAotLookup`。基线配置 `config/minisys.yaml` 保持 `aot_lookup: false` 以兼容 QEMU 与已归档的第一套 bitstream；第二套板级配置 `config/minisys_aotlookup.yaml`（`VARIANT=aotlookup`）开启 `aot_lookup: true` 并生成含查表指令的 SoC bitstream。AOT 编译器支持 `--hw-aot-lookup`，`make -C aot test-aot-lookup` 可验证其指令编码与表模型。

### 2.5 硬件仿真与测试

硬件验证分为可直接运行的 Verilator 回归、CDC 专项回归和需要先 elaborate 的 SoC 仿真三层；具体 testbench 保留在 `rtl/` 下，入口如下：

| 命令 / 脚本 | 覆盖内容与主要 testbench |
|---|---|
| `make eth-sim` | `tools/test_eth.sh`：`rtl/eth-1g/tb/eth_mac_tb.sv` 与 `rtl/minieth-1g/tb/tb_eth_tx_pcs_rx.sv`，覆盖帧长/CRC/IFG、100M 回环、SGMII/1000X PCS 与校验和 |
| `make eth-rmii-sim` | `rtl/eth-1g/tb/eth_rmii_tb.sv`：RMII 10M/100M 回环、错误注入、背压与边界帧长 |
| `make phy-init-sim` | `rtl/board/tb/lan8720a_init_tb.sv`：LAN8720A PHY ID 守卫、BMCR 复位与离线初始化流程 |
| `make eth-top-sim` | `rtl/eth-1g/tb/eth_minisys_top_tb.sv`：`eth_minisys_top` 的 8 槽 MTU 1500 队列、溢出/丢包、CSR 与校验和 |
| `make boot-sim` | `rtl/spi-boot/tb/spi_autoboot_a7_tb.sv`：FFSP v1 头部/分区 CRC32、DDR 边界、复位门控与 `jtag_override` 5 组用例 |
| `make ram-sim` | `rtl/naxriscv/tb/ffff_sdp_ram_be_tb.sv`：`ffff_sdp_ram_be` 字节写使能 BRAM 全扫、同址冲突与随机压力 |
| `make board-smoke` | 构建 `rtl/board/tb/board_smoke.S` / `cpu_paths.S` 的 board/sim/cpu_paths 测试镜像，供板级与 SoC 仿真使用 |
| `make soc-sim` / `make soc-sim VARIANT=aotlookup` | `rtl/soc/tb/minisys_soc_top_tb.sv`：基于生成后的 `build/rtl/<variant>/MinisysSoC.v`，覆盖 SPI 冷启动、JTAG 旁路、预装 DDR 与 CPU 驱动的 RMII 回环；需先完成 `make gen VARIANT=...` 与 `make soc-rtl VARIANT=...` |
| `bash tools/test_eth_cdc.sh` | 以太网 CDC/队列专项回归：`eth_cdc_tb.sv`、`eth_queue_cdc_tb.sv`、`eth_minisys_cdc_tb.sv`，多时钟比/相位/复位压力 |
| `bash tools/test_board_cdc.sh` | 板级 CDC/控制回归：`minisys_board_top_tb.sv` 配合 `board_ip_stubs.sv` 的独立时钟/错误相位测试，随后调用 `boot-sim`、`phy-init-sim`、`soc-sim` |

说明：

- 上述 active 回归在 `build/` 下生成仿真目录；`make eth-sim`、`eth-rmii-sim`、`phy-init-sim`、`eth-top-sim`、`boot-sim`、`ram-sim` 和 `tools/test_eth_cdc.sh` 在干净树中可直接运行（仅依赖 Verilator 5.046）。
- `make soc-sim` 依赖 `make gen` 与 `make soc-rtl` 生成 `build/rtl/<variant>/MinisysSoC.v` 与 `build/gen/<profile>/minisys_params.svh`；`soc-rtl` 需要第 5 节声明的 JDK/sbt（首次可能需要 Maven Central 或依赖缓存）。单核 baseline 与 `aotlookup` 变体都已通过 `make soc-sim` 的 SPI 冷启动、JTAG 预装 DDR、RMII 回环和 `cpu_paths` 场景。
- 依赖旧双核 `NaxDualHierarchy` 的历史 testbench（`prefetch_soc_fixture.sv`、`tb_l2_prefetch.sv`、`tb_l1d_l2_prefetch_coherency.sv`、`tb_zbb_split.sv`、`tb_aot_lookup.sv`）已删除；当前只保留与单核 `MinisysCore`/`MinisysSoC` 匹配的 testbench。AOT lookup 的编码/表模型回归保留在 `make -C aot test-aot-lookup`，单核查表指令功能 smoke 在 `build/soc`/Verilator 中验证。

## 3. 关键技术设计模型与取舍

本节说明“为什么这样设计”和跨层模型；具体字段、函数与实现细节以各目录源码为准。

### 3.1 单一配置源与 ABI 单一真相

- `config/minisys.yaml` 是跨层常量唯一人工编辑源：CPU 参数、缓存/VIPT 约束、DDR/MMIO/中断号、FFSP 偏移、网络地址与端口。`tools/ffff_build/` 执行 `model → invariants → emit → drift/check`，生成 BSP JSON、Rust 常量、RTL 参数和 Vivado 变量。
- `abi/ffff_abi.json` 是 syscall 编号、错误码和 ABI 版本的单一来源，`tools/abi_gen.py` 生成内核/user/SDK/PageFS 共享的 Rust/C 头文件，并检查源码漂移。
- 原因：硬件、BootInfo、内核、SDK 和主机 PageFS 之间存在大量地址/端口/偏移契约；单源生成避免“改了 RTL 忘记改内核”的隐性失配，并让 `make check` 在漂移时直接失败。

### 3.2 最小 M-mode 与 QEMU/实板一致的特权模型

- S-mode 负责通用 OS 服务，M-mode 只保留无法委托的机器操作：M→S 陷阱转发、PMP/计数器放行、定时器转发、shutdown/console 极简调用；不采用 `mstatus.MPRV=1` 越权模拟，避免绕过用户页权限检查。
- NaxRiscv 不硬件置 Sv39 `A/D` 位，内核建立叶 PTE 时显式维护 `A=1`（可写再置 `D=1`），并把无效映射和缺页状态机置于内核控制之下。
- 原因：QEMU 与 FPGA 在 PMP、A/D、非对齐访问和异常委托上行为不同；把差异收拢到 M-mode 与 `BootInfo`，可以让同一份 S-mode 内核和门禁逻辑在两端运行。

### 3.3 地址空间、缺页与 512 MiB 预算

- 用户下半区为 AOT guest 段、import 哨兵区、翻译后 RX 代码/PC Map、匿名/文件堆与线程栈池；内核上半区为物理内存/MMIO 直映与高半区 `.text/.data`。所有用户内存访问通过类型化 `UserPtr` 校验跨页与权限，避免把内核指针泄露给用户。
- 物理内存采用 Buddy 帧分配器 + slab 小对象分配；VMA 区分匿名与文件后备，缺页状态机为 `Absent → Loading → Resident | Error`，同一页并发缺页合并，等待网络时释放 VM 锁；填充 RX 页后执行 `sfence.vma` / `fence.i`。
- 无 swap。内存压力下只按 Clock/LRU 回收可重建的干净只读文件页，不丢弃脏页、匿名堆、栈、内核栈或网络关键缓冲；进程/全局记账与 OOM 策略决定回收与拒绝时机。
- 原因：512 MiB 需容纳内核、页表、任务栈、网络缓冲以及约 156 MiB 的 RV64 AOT 代码和 40 MiB PC Map；可回收文件页模型允许按需装载大体量游戏镜像，而避免把有限 RAM 全量常驻。

### 3.4 PageFS：主机 ext2/qcow2 与客户机按需分页

- 客户机只看到单一 `/rw`：VFS/FD/flock/属性/目录缓存和文件页缓存留在板端；文件 ID、页请求与元数据操作走 IPv4 TCP 10820 到主机侧 PageFS 服务。主机侧以 Rust PageFS 前端连接 ext2 rev1 底图（通过私有 Unix socket 的 `qemu-nbd` 挂载 qcow2 增量盘），并用主机侧 WAL 记录持久化元数据提交。
- 协议 v2 提供握手/镜像身份校验、页面读/写、目录与属性操作、持久化提交/FLUSH、重连与丢页规则；主机底图变化或重连身份不符时拒绝混用（`-ESTALE`），避免旧文件页进入新映射。
- 原因：在 FPGA 侧实现完整 ext2 写入/日志/崩溃恢复代价高；把复杂目录与持久化放在主机、把按需分页和用户可见 VFS 语义放在板端，既保持 OS 的文件抽象，又适配 512 MiB + 慢速网络。

### 3.5 调度、等待与进程隔离

- 单核 round-robin 就绪队列 + 统一 `mtime` deadline 队列；用户态以 **4 ms** 时间片抢占，内核在安全点切换。每次切换保存/恢复完整整数与 FP 上下文（`f0–f31`、`fcsr/frm/fflags`），内核编译期禁用硬件 FP 以避免隐式破坏用户 FP 状态。
- 统一可等待事件模型把条件位、FIFO 等待队列与调度器 `park/wake` 解耦：检查条件与入队在关中断临界区完成，唤醒、超时、取消只有一个赢家；`park`/`wake` 同时作为用户 futex 原语。
- 进程/线程、信号、FD、pipe、OOM 记账和 typed user pointer 共同构成隔离边界；用户异常可终止单个应用而不破坏 Shell。
- 设计取舍：曾评估 16 ms 时间片，未带来吞吐收益且恶化唤醒/门禁延迟，因此保留 4 ms。

### 3.6 网络、QoS 与文件/控制流隔离

- 仅支持 IPv4（静态实验网 `10.77.0.0/24`，主机 `10.77.0.1`，板端/QEMU `10.77.0.2`；游戏 UDP 34197，PageFS TCP 10820），不实现 IPv6。
- `smoltcp` 协议栈由单一 `netd` 任务驱动轮询与 IRQ 唤醒，避免在持锁路径中等待网络；socket、PageFS 和 NBD 通过事件等待唤醒。
- QoS 使用“在途请求槽位数 + 在途字节数”双预算（例如 NBD 限流）限制后台文件页读取，给游戏 UDP 和 Shell 保留独立响应预算，防止大文件缺页或地图传输饿死心跳。

### 3.7 AOT 翻译与原生运行时边界

- AOT 编译器把 ARM64 PIE 静态翻译为确定性的 RV64 guest 代码与 PC Map，并把 ABI 导入解析为静态槽；运行时 `aot_runner` 由 Rust 核心运行时、汇编调用桥和少量 freestanding C 叶函数组成，不依赖 glibc/dlsym 运行时动态链接。
- 两类导入路径严格区分：仅纯整数、非阻塞叶函数允许走快速整数调用桥；可能阻塞、缺页、重入或调用回调的服务进入完整桥，并先完整保存 guest 状态。未实现导入必须带符号名/PC 受控中止，禁止返回假成功。
- AOT 关注浮点/向量 lane、NZCV 活性、寄存器缓存、未对齐访存回退和分支/布局 profile；资产包内的 SPEC2017 脚本与 `tools/pgo/` 保留 A0 RV64 glibc 对照与 PGO 采样/映射工具。硬件 AOT lookup 由第二套 `aotlookup` 配置/bitstream 与 `--hw-aot-lookup` 生成物共同启用：Factorio lookup 翻译在 224,254 个间接跳转点生成 CUSTOM-0 lookup；SPEC 531 lookup 版本生成 172 个 lookup 点。翻译产物在构建期静态校验编码；这些 CUSTOM-0 二进制只能在该实板上通过 `aot_runner`/硬件执行，不能在 QEMU 中执行。

### 3.8 已验证的性能与资源结论

- M3 QEMU 100-tick 基准使用 192×192 预生成 Vanilla 存档（避免启动期地图生成抖动）并匹配原生 ARM64 checksum；当前 `make m3-gate` 的 full 流程约 51.8 s 通过。
- 4 ms 抢占时间片优于或等同于 16 ms，同时延迟更低，因此不采用 16 ms。
- PageFS/内核缺页路径以按需读页和少量固定缓冲工作；实板曾以同一内核 + PageFS + AOT 运行 192×192 Vanilla 并完成真实 x64 客户端加入验证。板端最终性能仍受 CPU 频率、缓存、网络与主机 PageFS 延迟影响，不能把 QEMU 结果直接外推为板端 UPS。
- 第二套 `aotlookup` SoC bitstream 在 **90.909 MHz** 下完成时序收敛：`WNS=+0.029 ns`、`TNS=0.000 ns`、0 个失败端点（132,767 端点），`WHS=+0.012 ns`；50 MHz RMII `WNS=+5.573 ns`。最终采用 `Performance_ExtraTimingOpt` + post-route phys-opt，保留现有 pblock floorplan；资源约 44,363 LUT（69.97%）、31,176 FF（24.59%）、48 RAMB36 + 3 RAMB18、25 DSP。时序裕量较小（约 29 ps），裁剪/修改 RTL 后需重新检查关键路径与 floorplan。
- 第二套 lookup bitstream 实板验证结果（同一板卡、同一镜像/内核，CUSTOM-0 不经 QEMU）：
  - lookup Factorio `aot_runner --version`：PASS，9.840 s；
  - lookup Factorio 192×192 Vanilla 100-tick benchmark：PASS，整命令 461.406 s，内部 `Performed 100 updates in 1487.614 ms`，`checksum: 4015238786`（与预期一致）；
  - SPEC2017 531 AOT（`test.txt`，输出 3668 B，输出逐字节一致）：
    - aligned：baseline 2497.390 s → lookup 2447.575 s（约 1.0204×，+2.04%）
    - unaligned：baseline 2513.638 s → lookup 2447.029 s（约 1.0272×，+2.72%）
  - 四组 SPEC 均 `[AOT-EXIT] code=0`，`Nodes: 9568579 (65.27% qnodes)`；单条命令超时在实板上需放宽到 5400 s 级别。
  - 实测速度提升主要来自把软件间接跳转分派替换为硬件 lookup；收益有限但正向，且 lookup 与 baseline 输出一致。

### 3.9 AOT 采样/PGO 所需内容

本节说明离线 AOT 采样（PGO）实际需要哪些输入和工具；当前仓库只保留工具和少量已归档 profile，**不包含 Factorio 的历史 18,360 站点 unaligned profile**。

1. **待翻译的 guest ELF（固定哈希）**：采样对象必须是最终要运行的那份 ARM64 guest ELF，例如 Factorio 2.1.24 的 `build/a0/factorio/bin/arm64/factorio`（SHA-256 `cda871c258914ec16270c3f99ac2d971dffd28d0535c9e7dc639e52eb3189db8`）或 SPEC 的 `assets/spec2017/bin/deepsjeng_r.arm64.board`（SHA-256 `75bf043ed38241e2315b2edb3d84ed5f8da99df1f7054a1c4b8ed04b19e64a37`）。不同 ELF/版本不能混用 profile。
2. **AOT 编译器与 baseline 控制可执行文件**：`aot/`（C++17 + Capstone 5.0.6，`source tools/env.sh` 后 `make -C aot all BUILD=...`）；先用 `--register-cache --eager-flags`（**不要加 `--hw-aot-lookup`**）构建 QEMU 可运行的 RV64 基线 ELF。`make a0-build`/`tools/a0_headless.py build` 会自动完成 Factorio 服务端解压、AOT 控制 ELF、PGO 插件、`rv_map.bin`/`bbs_meta.bin` 构建。
3. **QEMU 用户态与插件环境**：`toolchains/qemu-rv64/bin/qemu-riscv64`（10.2.2，需带 `--enable-plugins` 的 plugin API 头文件 `toolchains/qemu-rv64/include/qemu/qemu-plugin.h`，由 `tools/env.sh` 导出 `QEMU_PLUGIN_INCLUDE`）；宿主 `gcc`、`pkg-config`、GLib 2.0 开发头库；采样插件源码 `tools/pgo/rv64_pgo_plugin.c`：
   ```bash
   gcc -O2 -fPIC -shared -I"$QEMU_PLUGIN_INCLUDE" \
  $(pkg-config --cflags glib-2.0) tools/pgo/rv64_pgo_plugin.c \
  -o build/a0/rv64_pgo_plugin.so $(pkg-config --libs glib-2.0)
   ```
4. **RV64→ARM64 PC/基本块映射**：`tools/pgo/prep_rv_map.py --elf-rv <baseline-rv-elf> --elf-arm <arm64-guest-elf> --out build/a0/map`，依赖宿主 GNU `readelf`/`nm`（binutils），生成 `rv_map.bin` 和 `bbs_meta.bin`；插件需要它们把 RV64 执行计数映射回 ARM64 guest PC。
5. **确定性采样运行**：用 baseline RV64 控制 ELF 在 QEMU 中运行固定场景（例如 Factorio `--benchmark /path/vanilla.zip --benchmark-ticks 100 --benchmark-runs 1 --no-log-rotation`，单线程、隔离 IPv4、固定存档/种子），并传入插件参数：
   ```bash
   qemu-riscv64 -cpu rv64,zba=true,zbb=true,zbs=true,zicond=true \
  -plugin build/a0/rv64_pgo_plugin.so,map=build/a0/map/rv_map.bin,out=build/a0/pgo_bench100 \
  <baseline-rv-elf> --config <ini> --benchmark <save.zip> \
  --benchmark-ticks 100 --benchmark-runs 1 --no-log-rotation
   ```
   插件输出 `<prefix>.bb.bin`（BB 命中）、`<prefix>.ind.txt`（间接边）、`<prefix>.unal.txt`（非对齐访问 PC）和 `<prefix>.breakdown.json`；workload 的结果/checksum 必须与原生 ARM64 对照一致后，profile 才可用。
6. **转换为 AOT profile**：`assets/spec2017/scripts/make_profile.py --prefix <prefix> --meta build/a0/map/bbs_meta.bin --out <profile-dir> [--min-layout-hits 32] [--min-unaligned-hits 1]`，生成：
   - `branch.edges`：`<from_hex> <to_hex> <hits>` 间接跳转采样，用于 `--branch-profile`（热间接分派特化）；
   - `layout.edges`：`<from_hex> <to_hex> <hits>` 热边/布局采样，用于 `--layout-profile`（热代码布局与 memory call 守卫）；
   - `unaligned.pcs`：每行一个 ARM64 guest PC（可带 `# hits=` 注释），用于 `--unaligned-profile`（热点非对齐访存生成字节回退，避免在 NaxRiscv 上落到 M-mode 软件模拟）。
7. **重新翻译与校验**：把 profile 传给 AOT 编译器，例如：
   ```bash
   make -C aot BUILD=build/a0/aot PIE_IN=<arm64-elf> PIE_OUT=<out-elf> \
  PIE_FLAGS="--register-cache --eager-flags \
       --branch-profile <dir>/branch.edges \
       --layout-profile <dir>/layout.edges \
       --unaligned-profile <dir>/unaligned.pcs" pie
   ```
   处理硬件 lookup 变体时再加 `--hw-aot-lookup`，并用 `aot/tests/test_aot_lookup.py`/`assets/spec2017/scripts/verify_aot_lookup.py` 静态校验 CUSTOM-0；lookup 二进制不得交给 QEMU。

**当前归档情况**：`assets/spec2017/profiles/deepsjeng_r.unaligned.pcs` 已归档（24 个 SPEC 非对齐站点），`assets/spec2017/scripts/{build_aot_sets.py,verify_aot_lookup.py}` 可复现 SPEC lookup AOT 目录；Factorio 的历史 `unaligned.pcs`（18,360 站点）未随当前资产归档，因此现有 `assets/factorio/factorio-aot-lookup.tar.xz` 只包含 `--register-cache --eager-flags --hw-aot-lookup`，不含 unaligned profile——这也是实板 439 s 启动的主要性能回归来源（旧版带 unaligned profile 的实板记录约 174.9 s）。需要恢复该性能时，按上述流程在 baseline Factorio AOT 上重新采样并重建 lookup 归档/底图。

## 4. 目录结构

| 路径 | 内容 |
|---|---|
| `os/` | Rust `no_std` 内核：M-mode 启动、Sv39/地址空间、VMA/PageFS、OOM/记账、调度/等待事件、进程/信号/FD/pipe、Shell、网络驱动 |
| `aot/` | ARM64→RV64 AOT 编译器、C/汇编运行时与 `aot/runtime-native`（`aot_runner`） |
| `user/` | 内核门禁使用的原生用户程序与 `libffff` |
| `tools/` | 配置生成、ABI 生成、QEMU/实板门禁、PageFS 服务、SDK、PGO、Vivado/Flash 工具、Flash 串口工具 |
| `config/` | 单源硬件配置 `minisys.yaml` 与 `schema.json` |
| `abi/ffff_abi.json` | 单源 syscall ABI 描述（内核、用户库和 SDK 共用） |
| `rtl/` | NaxRiscv/SpinalHDL、Minisys 板级 SoC、以太网、SPI 启动 RTL 与 testbench |
| `assets/` | 本地外部静态资产目录（不纳入公开 Git） |
| `toolchains/` | 本地离线工具链（被 `.gitignore` 忽略，需按本文声明准备） |

## 5. 环境与外部工具链声明

### 5.1 主机与验证基线

本仓库在 **x86_64 Linux** 上验证（Fedora 45 主机，内核 7.3）。`toolchains/` 不纳入 Git；`tools/userland-sdk/toolchain-lock.json` 记录 SDK/QEMU 关键文件的 SHA-256 与版本，其余组件如下表显式声明。若更换工具版本，需先复核门禁和 AOT 输出，不要只看文件名。

| 组件 | 验证版本 | 仓库路径 / 获取方式 | 用途 |
|---|---|---|---|
| Python | 3.15.3（系统 `python3`） | 系统包；脚本仅用标准库 | 全部 `tools/` 编排、门禁、生成器；运行门禁不依赖 pip 包 |
| Bash、GNU Make、GNU 工具集 | GNU Make 4.4.1、GCC/G++ 16.2.1、binutils 2.47.x；`timeout`/`flock` 等 coreutils/util-linux | 系统包 | Makefile、AOT C++ 编译、测试超时/串口/文件操作 |
| pkg-config + GLib | pkg-config 2.5.1、glib-2.0 2.90.2 开发头库 | 系统包（`glib2-devel`） | `make a0-build` 编译 `tools/pgo/rv64_pgo_plugin.c` |
| Rust 工具链 | rustc/cargo **1.100.1**；目标 `riscv64imac-unknown-none-elf`、`riscv64gc-unknown-none-elf`、主机 `x86_64-unknown-linux-gnu` | `toolchains/rust/`；从 Rust 官方 1.100.1 发行物安装/解压，保留 `bin/rustc`、`bin/cargo` 与 `lib/rustlib` 目标组件；哈希见 `toolchain-lock.json` | 内核、用户 ELF、AOT runtime、主机单测 |
| RV64 交叉工具链 | Bootlin `riscv64-lp64d--glibc--stable-2024.05-1`：GCC 13.3.0、binutils 2.41、GDB 14.2、glibc 2.39 | `toolchains/rv64/`；从 `toolchains.bootlin.com` 下载对应包解压，移动目录后运行 `toolchains/rv64/relocate-sdk.sh`；哈希见 `toolchain-lock.json` | 内核/用户 C、链接、objcopy/objdump/readelf、系统调用桩 |
| ARM64 交叉工具链 | GNU binutils **2.47.20260726**（Fedora `binutils-aarch64-linux-gnu`） | `toolchains/arm64/bin/aarch64-linux-gnu-*` | AOT fixture 汇编/链接、符号/反汇编检查；`ARM_CROSS` 前缀 |
| ARM64 用户态运行环境 | Fedora 45 `qemu-user` **11.1.3**；Ubuntu 24.04 AArch64 glibc **2.39** 运行库 | `toolchains/arm64/bin/qemu-aarch64` 与 `toolchains/arm64/sysroot/lib/`（仅保留运行 AOT fixture 所需运行库） | 运行 ARM64 对照 fixture |
| QEMU (RV64) | QEMU **10.2.2** `qemu-riscv64`、`qemu-system-riscv64`、`pc-bios`、QEMU plugin API 头文件 | `toolchains/qemu-rv64/{bin,pc-bios,include/qemu}`；从 QEMU 10.2.2 源码以 `riscv64-linux-user`、`riscv64-softmmu` 和 `--enable-plugins` 构建后安装到该目录；二进制哈希见 `toolchain-lock.json` | 用户态/系统态门禁与 A0 PGO 插件；`tools/bin/qemu-system-riscv64` 包装 `-L pc-bios` |
| QEMU 块工具 | Fedora 45 `qemu-img` 包提供的 **11.1.3** `qemu-img`、`qemu-nbd` | `toolchains/qemu-tools/`；`dnf download qemu-img` 后 `rpm2cpio qemu-img-11.1.3-1.fc45.x86_64.rpm | cpio -idm`，复制 `usr/bin/qemu-{img,nbd}`；依赖 Fedora 45 系统库（glib2、gnutls、liburing、libaio、fuse3 等）；哈希见 `toolchain-lock.json` | PageFS 的 qcow2/NBD 数据面 |
| Capstone | **5.0.6** 头文件与 `libcapstone.so.5` | `toolchains/capstone/{include,lib}`；Capstone 官方 5.0.6 发行物 | AOT 编译器反汇编/翻译；`tools/env.sh` 导出 `CAPSTONE_INCLUDE`/`CAPSTONE_LIB` |
| Verilator + DTC/strace | Verilator **5.046**（Fedora 包）；DTC 1.8.1、strace 7.2 | `toolchains/hdl/verilator`、`toolchains/host/bin/`；Fedora 45 包解出或本地构建；`tools/bin/verilator` 设置 `VERILATOR_ROOT`/库路径 | RTL 仿真（`make eth-sim`、`eth-rmii-sim`、`eth-top-sim`、`boot-sim`、`ram-sim`、`soc-sim`）与调试 |
| JDK + sbt | Temurin OpenJDK **17.0.20.1**；sbt-launch **1.6.0**；Scala 2.12.18（由 sbt 解析） | `toolchains/hdl/jdk`、`toolchains/hdl/sbt-launch-1.6.0.jar`、`toolchains/hdl/repositories`；JDK 用 Eclipse Temurin 17 包，sbt 启动 jar 用官方 1.6.0；首次 `make rtl/soc-rtl` 需 Maven Central 网络或在 `build/cache/` 预置依赖缓存 | 生成 NaxRiscv/MinisysSoC Verilog |
| Vivado | **Vivado 2026.2**（器件 `xc7a100tfgg484-1`） | 用户自行安装；执行前 `source ~/.bashrc.d/vivado.sh`（或等价设置 `XILINX_VIVADO`/`PATH`） | 重建 bitstream/刷写器、JTAG 加载 DDR/Flash、MIG 综合 |
| 主机网络/文件系统工具 | `passt` 0^20261204；e2fsprogs 1.47.4（`mke2fs`/`e2fsck`/`debugfs`） | 系统包；QEMU 门禁固定调用 `/usr/bin/passt` | 用户态网络回环与 ext2 镜像打包/校验 |
| Factorio | **2.1.24** ARM64 Headless 服务端（外部资产包）与 x86_64 完整客户端（外部提供） | 放入本地 `assets/factorio/`；客户端需用户自备正版安装，通过 `FFFF_FACTORIO_CLIENT` 指向（默认 `assets/factorio/client`，含 `bin/x64/factorio` 与 `data/`） | M3 QEMU/实板服务端与真实客户端联机门禁 |
| SPEC CPU 2017 531 修改版 | `deepsjeng_r` 修改源码、评估数据/配置与多组二进制 | 放入本地 `assets/spec2017/`；原 SPEC 许可证约束仍适用，仓库不分发官方 SPEC ISO | 对照、AOT/PGO 评估与 §531 修改实验 |
| 实板硬件/连接 | EDK-A7-Minisys-IV3.2-100T、Xilinx USB JTAG 线、QSPI Flash；主机 UART `usb-Xilinx_TUL_1234-tul-if01-port0`；网卡接口名/MAC 需匹配 `tools/m2_board.py` 中配置 | 实板流程必需；`m2_board.py`/`tools/flash` 中路径和网卡常量可按实验环境调整 | M2/M3 实板门禁、Flash 刷写与冷启动观察 |

`source tools/env.sh` 将 Rust、RV64/ARM64 交叉工具链、QEMU、Verilator 和 Capstone 加入环境；`make doctor` 可做基本自检。Vivado 2026.2 目标另需 `source ~/.bashrc.d/vivado.sh`。

## 6. 构建、验证与复现

### 6.1 构建流程与常见坑

仓库没有预置 `build/`、`toolchains/` 或大型资产：先在根目录准备第 5 节声明的工具链并 `source tools/env.sh`，再将资产包放入本地 `assets/`，然后按下面顺序构建。纯源码/主机单测可在有资产前做部分检查，但 Factorio/SPEC/实板门禁需要对应资产。所有生成物、日志和临时镜像都在被忽略的 `build/` 下，可随时整体删除重来。

```text
config/minisys.yaml + config/schema.json
        │  python3 -m tools.ffff_build.gen
        ▼
build/gen/minisys_v1/  (BSP/JSON、Rust 常量、Scala 参数、AOT flags、Vivado 变量)
        │
        ├─ make m0-gate / m1-gate / m2-gate / m3-gate  → build/os、build/m2、build/m3
        ├─ make rtl / soc-rtl VARIANT=... → sbt → build/rtl/<variant>/*.v → make soc-sim
        └─ make h0-2b-board VARIANT=aotlookup → Vivado → 第二套 bitstream
```

1. **先生成配置**：运行 `source tools/env.sh` 后，`make gen` 是后续大多数目标的前置步骤。默认 `VARIANT=baseline` 使用 `config/minisys.yaml` → `build/gen/minisys_v1/`；`VARIANT=aotlookup`（或 `make gen-aotlookup`）使用 `config/minisys_aotlookup.yaml` → `build/gen/minisys_aotlookup/`。`make check` 必须在对应 `make gen` 之后运行，否则会因生成物不存在报 drift 缺失。
2. **进入子目标**：`make test-gen`、`make test-host` 可在 `make gen` 后运行；`make m0-gate`/`m1-gate`/`m2-gate`/`m3-gate` 会自动执行 `gen`，但 `m2_board` 等实板脚本依赖前面门禁生成的内核/镜像。`make m3-gate` 首次会解压服务端资产并自动翻译 AOT（约数秒到数十秒），不需要手工准备 `build/m3/aot`。
3. **RTL/仿真流程**：`make rtl VARIANT=...` 生成单核 `build/rtl/<variant>/NaxRiscv.v`；`make soc-rtl VARIANT=...` 生成完整 `build/rtl/<variant>/MinisysSoC.v`（`baseline` 或 `aotlookup`）。`make soc-sim VARIANT=...` 依赖对应 `make gen VARIANT=...` + `make soc-rtl VARIANT=...` 的产物（`build/gen/<profile>/minisys_params.svh` 与 `build/rtl/<variant>/MinisysSoC.v`），干净树不能直接只跑 `make soc-sim`；两个 sbt elaboration 也不要并发运行，它们共用 `rtl/naxriscv/target/`。`tools/test_board_cdc.sh` 内部也会调用 `make soc-sim`，需先完成这两个前置步骤。不要把 `tools/bin/sbt` 直接在仓库根目录执行——它应在 `rtl/naxriscv` 目录下通过 Makefile 目标运行，否则会在根目录创建额外的 sbt `project/`/`target/`。
4. **离线与缓存边界**：运行 QEMU/测试/门禁本身不访问网络，也不启动容器；但首次 `make rtl`/`make soc-rtl` 的 sbt 需要解析 Scala/sbt 依赖，要求能访问 Maven Central 或已有 `build/cache/`。`build/` 删除后该缓存也会消失，必要时先联网执行一次 RTL 生成。
5. **实板与 FPGA**：`make m2_board` 需要先运行 `make m2-gate` 与 `make m3-gate`（生成 `build/os`、`build/m3/factorio-m3.ext2`、`build/os/bootinfo.bin`），并要求 FPGA 已加载相应 bitstream、UART 和网卡路径匹配脚本中的默认值。重建第二套 bitstream 使用 `make h0-2b-board VARIANT=aotlookup`（或先 `soc-rtl-aotlookup` 再运行 Vivado 脚本），并先 `source ~/.bashrc.d/vivado.sh`；Vivado 工程、日志和中间数据库全部写在 `build/vivado/` 下，不要并发运行多个综合/PnR 任务。已归档的 baseline bitstream 不覆盖。
6. **硬件特设指令与 QEMU 边界**：`--hw-aot-lookup` 生成的 RV64 二进制含 CUSTOM-0 查表指令，不能在 QEMU 上执行，只能在启用了对应 RTL 插件和 bitstream 的实板上运行；不支持特设指令的基线翻译产物才用于 QEMU 门禁。选择哪一版 RTL/bitstream/AOT 产物时必须保持一致，混用会得到非法指令异常或错误结果。

### 6.2 基础门禁

```bash
cd /path/to/FFFF-OS
source tools/env.sh
make doctor
make gen                 # 从 config/minisys.yaml 生成 BSP/RTL/AOT/Vivado 产物
make check               # 检查生成物无漂移
make test-gen            # 单源配置/FFSP/BootInfo/PageFS WAL/SDK 等离线单测
make test-host           # OS 事件/VMA/FileFD/等待/内存/Shell/ABI 主机测试
make m0-gate             # M0 bare-metal 自测
make m1-gate             # M1 内核 + 用户 ELF QEMU 门禁
make m2-gate             # M2 PageFS/NBD/qcow2/ext2 QEMU 门禁
make m3-gate             # M3 512 MiB QEMU：AOT 翻译 + 100-tick 校验 + 192x192 Vanilla 开服
```

`make m3-gate` 会按约定的本地资产布局解出 pinned Factorio 服务端，用本地 AOT 编译器生成 `build/m3/aot/`，再打包 `build/m3/factorio-m3.ext2`。门禁使用 `--benchmark /rw/saves/vanilla.zip --benchmark-ticks 100` 做 checksum 校验，并在 `--start-server /rw/saves/vanilla.zip` 流程中验证 InGame、UDP 探针、`ps`/`free`/`stop`。

### 6.3 真实客户端联机测试

`tools/m3_client_join_test.py` 需要外部 x86_64 Factorio 2.1.24 完整客户端目录（不随仓库分发）：

```bash
FFFF_FACTORIO_CLIENT=/path/to/factorio \
  python3 -B tools/m3_client_join_test.py
```

默认目录为 `assets/factorio/client`。该测试复用 `build/m3/factorio-m3.ext2`，因此需先运行 `make m3-gate`（或 `python3 -B tools/m3_gate.py --stage smoke`）；没有授权客户端时只能运行 QEMU 服务端门禁，不能完成真实玩家加入验证。

### 6.4 A0/AOT 对照工具

```bash
make a0-build            # 解压服务端资产，构建 RV64 glibc 控制二元组与 PGO 插件
make a0-probe            # 重新翻译并检查固定 2.1.24 Headless 导入/PC 映射
make a0-run              # A0 建图/存档/重载内存基线

# 第二套硬件 lookup 软件资产的离线校验/重建（不运行 QEMU）：
python3 -m tools.factorio_asset verify-lookup
python3 -B assets/spec2017/scripts/build_aot_sets.py verify --json
python3 -B assets/spec2017/scripts/verify_aot_lookup.py
```

A0 使用独立隔离端口和 `build/a0/` 工作目录，不接触运行中的实板/容器/录屏服务。资产包内的 SPEC2017 `bench.py` 只允许选择 QEMU 兼容的 baseline 配置；lookup 产物用 `verify_aot_lookup.py`/`build_aot_sets.py` 做静态检查，或在实板上由 `aot_runner --aot-dir ...` 运行。以上资产相关命令需先放入本地资产包。

### 6.5 用户态 SDK

`tools/userland-sdk/` 是离线原生 ABI SDK（Rust `no_std`、freestanding C/C++）：`build-app` 构建静态 `ET_EXEC` ELF，`pack-ext2` 打包受限 ext2，`qemu-run` 在 QEMU 中运行，`board-run` 默认只做 dry-run 并拒绝写实板，需显式设置 `FFFF_SDK_BOARD_OPT_IN=1` 才允许 board handoff。工具链哈希在 `tools/userland-sdk/toolchain-lock.json`；可选静态 musl 适配层为 `c/musl_adapter.c`，不随仓库分发 musl 归档。

```bash
tools/userland-sdk/qemu-run --smoke
tools/userland-sdk/build-app --lang c --src tools/userland-sdk/examples/c-hello.c --name c-hello
tools/userland-sdk/pack-ext2 --out build/apps.ext2 build/userland-sdk/apps/c-hello/c-hello.elf
```

SDK 程序必须是 RV64GCB 静态 `ET_EXEC`；当前不支持 PIE、动态加载、共享库或运行期解释器。完整 SDK 文档与示例见 `tools/userland-sdk/` 源码和示例文件。

## 7. 实板流程

已有 bitstream 时可通过 JTAG 加载 DDR 内核并启动 PageFS 测试（`m2_board` 使用 `assets/board/minisys_board_top.ltx`，运行目录在 `build/board-runs/`）。先确保 FPGA 已加载板级 bitstream，并已运行 `make m2-gate` 与 `make m3-gate` 生成所需内核/镜像：

```bash
source tools/env.sh
python3 -B -m tools.m2_board                  # M2 板测
python3 -B -m tools.m2_board --aot-version    # 板端 Factorio --version
python3 -B -m tools.m2_board --serve-small    # 板端 192x192 Vanilla 开服
```

`--serve-small` 使用 `build/m3/factorio-m3.ext2` 与 `--start-server /rw/saves/vanilla.zip` 设置；脚本默认检查 UART 设备路径和主机网卡接口/MAC，非本实验环境需按第 5 节声明调整。`FFFF_BOARD_ASSETS` 可覆盖 `assets/board` 目录。

第二套 AOT lookup 硬件验证使用独立镜像/bitstream 与显式 opt-in，不会覆盖基线资产或写 Flash：

```bash
python3 -B tools/aot_lookup_board.py build-image --verify
python3 -B tools/m2_board.py --aot-lookup --dry-run --json
FFFF_BOARD_LOOKUP_OPT_IN=1 python3 -B tools/m2_board.py --aot-lookup \
  --program-bitstream --lookup-unaligned
# 可选：验证 lookup Factorio benchmark/checksum，或加入 SPEC baseline 对比
FFFF_BOARD_LOOKUP_OPT_IN=1 python3 -B tools/m2_board.py --aot-lookup \
  --program-bitstream --lookup-unaligned --lookup-benchmark --benchmark-ticks 100
```

`--aot-lookup` 依次验证：`aot_runner --version`（lookup Factorio）、`/rw/spec/aot-lookup` 与 `/rw/spec/aot-baseline` 的 SPEC AOT（可加 `--lookup-unaligned` 对比 unaligned 版本）；这些 CUSTOM-0 lookup 产物只允许在该 lookup bitstream/实板上运行，禁止交给 QEMU。

从源码重建 bitstream 与刷写器：

```bash
source tools/env.sh && source ~/.bashrc.d/vivado.sh
make h0-2b-board
vivado -mode batch -nojournal -log build/vivado/build_flash_writer.log \
  -source tools/vivado/build_flash_writer.tcl
```

刷写 Flash：先用 Vivado 加载刷写器 bitstream，然后运行串口刷写脚本（写入 `assets/board/ffsp-m2-bootinfo.bin`，校验 JEDEC ID 并逐页回读）：

```bash
vivado -mode batch -nojournal -source tools/vivado/program_rmii_probe.tcl \
  -tclargs assets/board/flash_writer_probe.bit
python3 -B tools/flash/write_ffsp.py
python3 -B tools/flash/cold_boot_test.py     # 从 Flash 冷启动并记录 build/flash/cold_boot_serial.log
```

直接加载 bitstream 到 FPGA：

```bash
vivado -mode batch -nojournal -source tools/vivado/program_rmii_probe.tcl \
  -tclargs assets/board/minisys_board_top.bit
```

## 8. 运行时边界与约定

- **IPv4 only**：主机 PageFS 使用 `10.77.0.1:10820/TCP`，板端游戏端口为 `10.77.0.2:34197/UDP`；不实现 IPv6，QEMU 网络通过 `passt` 隔离回环/直连网口。
- **原生用户程序静态链接**：只支持静态 `ET_EXEC`，不支持 PIE、动态链接器或共享库；应用需按 `tools/userland-sdk/ld/user.ld` 与原生 ABI 构建。
- **PageFS 失败语义**：挂载失败显式进入 `PageFS DEGRADED`，不静默使用 RamOverlay；客户机只见 `/rw`，主机侧 ext2 子集与 qcow2/WAL 数据面不替代完整 ext4。
- **AOT lookup 硬件变体**：CUSTOM-0 lookup/fill/flush 只在 `VARIANT=aotlookup` 生成的 bitstream 上执行；对应 Factorio lookup 归档与 SPEC AOT lookup 目录只可在实板上验证，QEMU 仅使用 baseline 翻译产物。fake/未实现导入继续受控中止，不能以返回成功掩盖缺失。
- **隔离要求**：所有构建、测试和实板脚本只操作本仓库和声明的端口/设备；项目不依赖 Podman 容器、录屏/导演进程或其他 `FFFF-*` 目录。`build/` 与 `toolchains/` 均被 `.gitignore` 忽略。
- **资产与工具边界**：公开 Git 仓库只保留源码、工具与文档；运行 QEMU/实板门禁所需的二进制资产单独准备并放入本地 `assets/`，x86_64 Factorio 正版客户端以及 Vivado/JDK 等按许可自行安装。首次使用 sbt 生成 RTL 需要可访问 Maven Central 或预先准备 `build/cache/` 缓存。
