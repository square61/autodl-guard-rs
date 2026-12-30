# AutoDL 算力守护台 (Rust 版)

<p align="center">
  <strong>轻量级 Windows 原生 AutoDL 桌面控制台 · 多卡并行抢机 · SSH 直连与内置终端 · 在线硬盘扩缩容 · 智能空闲自动关机</strong>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-0078D6?logo=windows" alt="Windows">
  <img src="https://img.shields.io/badge/Built%20With-Rust%20%2B%20WebView2-DEA584?logo=rust" alt="Rust">
  <img src="https://img.shields.io/badge/Memory-~15%20MB-16a34a" alt="Memory">
  <img src="https://img.shields.io/badge/Binary-~4%20MB%20Portable-fa541c" alt="Binary Size">
  <img src="https://img.shields.io/badge/Local%20API-REST%20JSON-7c3aed" alt="REST API">
</p>

---

## ✨ 项目简介

**AutoDL 算力守护台 (`AutoDLGuardRust`)** 是一个使用纯 **Rust**（`tao` + `wry` WebView2 + `russh` + `tiny_http`）构建的高性能 Windows 原生桌面客户端。

它将 AutoDL 网页端核心控制台完整迁移至本地桌面，并针对科研与大模型训练痛点，内置了**多卡型优先级无人值守抢卡**、**一键本地/内置 SSH 终端**、**数据盘容量筛选与在线扩容/缩容**以及**跑完首个 GPU 任务后自动关机省钱**的智能守护引擎。

- **超低资源占用**：单可执行文件约 `4 MB`（前端编译期完整内嵌，零外部 CDN 依赖），常驻工作集内存仅 **`~15 MB`**。
- **零空闲后台流量**：无等待中的抢卡任务时 **0 后台卡市轮询**；关闭主窗口自动最小化驻留系统右下角托盘，抢到实例瞬间弹出独立原生 Win32 提醒窗。
- **防重复扣费安全复核**：下单前二次全表重扫复核机器 `on_line == 2`、起租规则（`BaseN` / `UnitN`）与可扩容硬盘容量；遇到网络超时自动进入 `待核账 (needs_review)` 保护态，绝不盲目重放订单。
- **开放本地 REST API**：内置 `42` 个标准化 JSON 接口与通用已鉴权子账号透传端点，方便外部 Python / Shell 脚本自动化编排。

---

## 📸 应用界面预览

### 1. 算力市场 & 多卡组合抢机（支持硬盘扩容与三类镜像）
> 默认浏览全站全部卡型（不预设绑定任何特定显卡），支持同时勾选多种目标显卡并编排抢卡优先级、设置单卡最高限价、选择付费扩容数据盘容量（GB）以及切换**官方基础镜像 / 我的私有镜像 / CodeWithGPU 社区镜像**。

![算力市场与多卡抢卡](docs/screenshots/01-market.png)

### 2. 容器实例 & SSH 直连 & 本地磁盘在线扩缩容
> 完整对齐 AutoDL 容器实例工作流：直观展示系统盘与数据盘实时占用条（支持**在线扩容**与**缩容退费**）、余额不足 24 小时预警、关机 15 天自动释放倒计时；支持**正常开机 / 无卡模式开机（¥0.10/时） / 重启 / 定时关机 / 升降配 / 克隆 / 保存私有镜像**，并可按实例独立开关智能关机守护。

![容器实例与磁盘守护管理](docs/screenshots/02-instances.png)

### 3. 一键 SSH 连接与内置 `russh` 快捷终端
> 支持一键复制 SSH 登录指令与 `root` 密码（密码仅驻留本地内存，不落盘广播）、一键复制 `6006` 端口转发隧道命令、**一键拉起本机 Windows Terminal / PowerShell 直连 SSH**，或直接在应用**内置 SSH 快捷终端**中远程执行 `nvidia-smi`、`df -h` 等命令。

![内置SSH快捷终端](docs/screenshots/03-ssh-terminal.png)

### 4. 智能关机守护策略 & 本地开放 REST API 在线调试台
> 可视化调整 GPU 空闲确认分钟数与忙碌阈值；内置本地开放 REST API 接口目录检索、一键复制 `cURL` 示例与在线请求调试器。

![守护设置与开放API调试台](docs/screenshots/04-api-and-guard.png)

---

## 🚀 快速开始（免安装绿色版）

### 方式一：直接运行安装包（推荐）

1. 下载仓库 [`release/AutoDLGuardRust-v1.2.0-win64-portable.zip`](release/AutoDLGuardRust-v1.2.0-win64-portable.zip)（或直接使用 [`dist/`](dist/) 目录下的 `AutoDLGuardRust.exe` + `WebView2Loader.dll`），解压到任意文件夹。
2. 双击运行 **`AutoDLGuardRust.exe`**。
3. 首次启动会自动弹出 **AutoDL 子账号登录框**，输入你的 AutoDL 子账号（如 `subuser@your_main_id`）和登录密码，验证通过后自动保存在本地 `config.json`（已列入 `.gitignore`，仅存本机）。

> **运行环境要求**：Windows 10 / 11 (x64)。系统自带 Edge WebView2 Runtime 即可原生渲染窗口；若极简系统未安装 WebView2，程序会自动平滑回退使用系统默认浏览器打开控制台并保留右下角托盘图标。

### 方式二：从源码编译

```powershell
# 克隆仓库
git clone https://github.com/square61/autodl-guard-rs.git
cd autodl-guard-rs

# 运行全部单元测试
cargo test --bin AutoDLGuardRust

# 编译体积与性能优化的 Release 可执行文件
cargo build --release --bin AutoDLGuardRust
```

编译产物位于 `target\release\AutoDLGuardRust.exe`，与 [`dist/WebView2Loader.dll`](dist/WebView2Loader.dll) 置于同一目录即可独立运行。

---

## 🛡️ 智能关机守护状态机说明

很多自动关机脚本在「实例刚开机、训练代码还在准备数据或尚未启动」时就会误判空闲导致误关机。本应用在 `src/loops.rs` 与 `src/ssh.rs` 中实现了严格的四阶段状态机：

```text
waiting_first_gpu_task (等待首个 GPU 任务：即使空闲再久也绝不关机)
        │
        ▼  SSH 探测到真实 GPU 负载 (利用率 ≥ 阈值 / 显存 ≥ 阈值 / /dev/nvidia* 进程句柄)
gpu_task_running (训练/推理进行中；若仅 CPU 满载也会阻止关机)
        │
        ▼  GPU 与高负载进程全部结束
task_done_confirming (进入连续空闲倒计时；期间若新任务启动或 SSH 异常则自动清零重计)
        │
        ▼  连续空闲满设定时长（默认 15 分钟）
    auto_shut (自动发送关机指令停收 GPU 算力费，仅对按量计费实例生效)
```

---

## 🔌 本地开放 REST API 接口概览

程序启动后默认监听 `http://127.0.0.1:8765`（可通过环境变量 `PORT` 或同目录 `port.txt` 自定义端口）：

| 分类 | 方法与路径 | 功能说明 |
|---|---|---|
| **全局状态与目录** | `GET /api/state` | 获取实例、市场缓存、抢卡队列、镜像、钱包与守护状态快照 |
| | `GET /api/endpoints` | 获取全部 42 个本地开放 REST API 自描述目录 |
| | `GET /api/metrics` | 获取进程 PID、内存占用及累计接口字节流量 |
| **算力市场与抢卡** | `POST /api/scan` | 按需扫描算力市场（自动展开子账号可访问地区并识别企业区权限） |
| | `POST /api/grab/new` | 新建多卡并行抢卡任务（支持卡型优先级、限价、扩容数据盘 GB、三类镜像） |
| | `POST /api/rent` | 创建指定主机实例（支持按量二次复核下单与包日/包周/包月预付费） |
| **容器实例与磁盘** | `POST /api/power` | 实例开关机（支持 `mode: "non_gpu"` 无卡模式开机） |
| | `POST /api/instance/disk_preview` | 预览数据盘在线扩容/缩容上限与实时日费 |
| | `POST /api/instance/disk_change` | 执行数据盘在线扩容或缩容退费 |
| | `POST /api/instance/change_config` | 关机按量实例升降 GPU 卡数配置 |
| | `POST /api/instance/clone` | 同区克隆关机实例（可选拷贝 `/root/autodl-tmp` 数据盘） |
| | `POST /api/instance/save_image` | 将关机实例打包保存为我的私有镜像 |
| **SSH 实例与终端** | `POST /api/instance/ssh_cred` | 按需获取运行中实例的 SSH 登录命令、`root` 密码与本地隧道命令 |
| | `POST /api/instance/ssh_terminal` | 一键拉起本机 Windows Terminal / PowerShell 直连实例 SSH |
| | `POST /api/instance/ssh_exec` | 通过内置 `russh` 在实例内执行 Shell 命令并返回 `{output, elapsed_ms}` |
| **通用扩展透传** | `POST /api/autodl/call` | 复用当前子账号登录态与 401 自动重登，透传调用任意 `/api/v1/...` 接口 |

更详细的接口请求体参数、Python 调用示例与内部架构说明请参阅 [`应用移交文档.md`](应用移交文档.md)。

---

## 📁 仓库目录结构

```text
autodl-guard-rs/
├── assets/
│   ├── index.html          # 单文件零依赖前端控制台（编译期嵌入 EXE）
│   └── autodl.ico          # 应用与系统托盘图标
├── dist/
│   ├── AutoDLGuardRust.exe # 编译好的正式版单文件主程序
│   ├── WebView2Loader.dll  # WebView2 引导动态库
│   └── config.example.json # 账号配置文件模板（真实 config.json 已被 Git 忽略）
├── release/
│   └── AutoDLGuardRust-v1.2.0-win64-portable.zip  # 开箱即用免安装压缩包
├── docs/screenshots/       # 应用界面实机截图
├── src/
│   ├── main.rs             # 入口、单实例互斥、线程与窗口编排
│   ├── api.rs              # AutoDL 子账号鉴权与订单/请求封装
│   ├── loops.rs            # 市场扫描、全表复核抢机、三类镜像与关机守护循环
│   ├── httpd.rs            # 本地 tiny_http 服务与 42 个开放 REST API
│   ├── ssh.rs              # 纯 Rust russh GPU/CPU 忙碌探测与远程命令执行
│   ├── state.rs            # 原子无 BOM 状态持久化
│   └── winui.rs            # Win32 原生系统托盘、WebView2 窗口与抢卡提醒弹窗
├── build.rs                # Windows 资源图标嵌入脚本
├── Cargo.toml              # Rust 依赖与 Release LTO 体积优化配置
└── 应用移交文档.md          # 完整架构设计与本地开放 REST API 参数手册
```

---

## 🔒 隐私与安全设计

- **凭据本地隔离**：登录密码仅在本地 `config.json` 保存并在登录请求时进行 SHA-1 摘要换票；运行中实例的 `root` SSH 密码仅驻留在进程私有内存表中，**绝不写入 `guard_state.json` 或随 `/api/state` 广播**。
- **同源策略保护**：本地 HTTP 服务仅绑定 `127.0.0.1` 回环地址且不返回通配 CORS 头，防止外部网页跨域试探本机接口。
