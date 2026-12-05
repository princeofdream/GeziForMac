# 鸽子下载（GeZi）

> macOS 桌面端的**夸克网盘下载器** —— 基于 Tauri 2 + Vue 3 + Rust。
> 支持分享链接解析、免转存直链、多线程分块下载、断点续传与扫码登录。

> 🍴 **本仓库是 Fork**：Fork 自 [huaotem-bot/GeZi-downloader](https://github.com/huaotem-bot/GeZi-downloader)，
> 原作者 **Yi Yuan**。本仓库在其基础上重写为 Tauri 架构，原作者的署名与原始版权声明一律保留不变。
> 当前维护者：**princeofdream**（[princeofdream@outlook.com](mailto:princeofdream@outlook.com)）。

<p align="center">
  <img src="gezi-tauri/app/src-tauri/icons/icon.png" width="120" alt="鸽子下载">
</p>
<p align="center">
  <img src="https://img.shields.io/github/repo-size/princeofdream/GeziForMac?style=social" alt="Repo Size">
  <img src="https://visitor-badge.laobi.icu/badge?page_id=princeofdream.GeziForMac&radius=12" alt="Visitors">
  <img src="https://img.shields.io/github/license/princeofdream/GeziForMac?style=social" alt="License">
  <img src="https://img.shields.io/github/stars/princeofdream/GeziForMac?style=social" alt="Stars">
</p>

---

## ✨ 功能特性

### 下载
- **多线程分块传输**：8 MiB 定长分片、最多 32 条连接、分片任务队列 + worker 池，避免长尾拖慢整体速度。
- **慢连接抢占**：低速连接断开后把剩余区间放回队头，用新 TCP 连接重下；抢占额度按 worker 数持续补充。
- **断点续传**：暂停、软件重启、直链失效后都能接着下；续传状态每秒落盘到 `.geziresume`。
- **每片独立写盘**：worker 各自持有文件句柄，避免共享偏移导致写串。
- **取消即清理**：取消任务会删除本地残留；想保留进度请用「暂停」。

### 夸克网盘
- **分享链接解析**：支持 `/s/` 链接、提取码（`pwd=` 参数或「提取码」文本）。
- **免转存直链**：不占用网盘空间，直接下载；也可选择转存后下载。
- **我的网盘**：浏览目录、下载文件、删除文件、清理临时转存。
- **三种登录方式**：桌面内嵌登录窗自动抓 Cookie、扫码登录、手动粘贴 Cookie。

### 其他
- **下载历史**：记录解析与下载历史，支持从历史继续任务。
- **无头 Web 端**：同一套业务核心可编译为 axum 服务端，提供 HTTP API 与 SSE 进度推送，适合 NAS / 容器部署。

### 当前限制
- 目前**仅支持夸克网盘**；UC / 阿里云盘 / 迅雷云盘的类型枚举已预留，但尚无 Provider 实现。
- 旧版 WPF 的「边下边播」「多账号」「深色模式」「托盘悬浮窗」等功能尚未移植到 Tauri 版。
- `src/` 下的 .NET Framework / WPF 代码仅作历史参考，**不再构建、不再维护**。

---

## 🖥 系统要求

| 项 | 要求 |
|---|---|
| 操作系统 | **macOS 10.15+**（Apple Silicon / Intel 均支持） |
| 图形栈 | 系统自带 WKWebView，无需额外安装 WebKit 开发包 |
| 构建时 | Node.js 18+、Rust 工具链（edition 2024） |

> 当前版本**未配置代码签名与公证**。首次打开若被 Gatekeeper 拦截，
> 可在「系统设置 → 隐私与安全性」中放行，或右键应用选择「打开」。

---

## 🚀 使用

### 方式一：下载发行版（推荐）

1. 从 [Releases](https://github.com/princeofdream/GeziForMac/releases) 下载 `.dmg` 并打开。
2. 把应用拖入「应用程序」文件夹。
3. 首次运行按提示登录夸克账号（内嵌登录 / 扫码 / 手动 Cookie 三选一）。

### 方式二：开发模式

```bash
git clone https://github.com/princeofdream/GeziForMac.git
cd GeziForMac
./dev.sh
```

`dev.sh` 会安装前端依赖（首次）并启动 `npm run tauri dev`：Vite 热重载 + Rust debug 构建，
直接打开应用窗口，不生成 `.app` / `.dmg`，按 `Ctrl+C` 退出。

### 方式三：构建桌面安装包

```bash
./build.sh                          # 自动识别当前系统与架构
./build.sh -t macos -a arm64        # Apple Silicon
./build.sh -t macos -a x64          # Intel
```

- 中间产物：`output/build/macos.<arch>/`
- 最终产物：`output/target/macos.<arch>/`（`.app` / `.dmg`）
- Windows 入口为 `build.ps1`，参数一致；Linux 用 `build.sh -t linux`。
- 跨架构构建需先 `rustup target add aarch64-apple-darwin` 或 `x86_64-apple-darwin`；
  Tauri 不保证可直接交叉编译，建议在目标平台上构建。

### 方式四：构建无头 Web 端

```bash
cd gezi-tauri/app/scripts
./build-server.sh
```

产物位于 `output/target/<os>.<arch>/web/`，含 `gezi-server`、前端 `dist/` 与 `start.sh`，
默认监听 8787 端口。`--musl` 用于 Linux 静态链接，`--desktop` 可顺带构建桌面包。

---

## 🧱 项目结构

```
GeZi/
├── gezi-tauri/
│   ├── app/
│   │   ├── src/                       # Vue 3 前端（App.vue + api.ts）
│   │   ├── src-tauri/                 # Tauri 壳层：命令注册、窗口、内嵌登录
│   │   ├── crates/
│   │   │   ├── gezi-core/             # 统一 DTO 与 .geziresume 续传格式
│   │   │   ├── gezi-net/              # HTTP 客户端与 Cookie 工具
│   │   │   ├── gezi-providers/        # 网盘 Provider（目前仅夸克）
│   │   │   ├── gezi-engine/           # 分片调度、慢连接抢占、并发写盘
│   │   │   ├── gezi-service/          # 业务核心，不依赖 UI
│   │   │   └── gezi-server/           # axum 无头服务端（HTTP + SSE）
│   │   ├── scripts/build-server.sh    # 无头端打包
│   │   └── Cargo.toml                 # Rust workspace
│   └── probe/                         # 独立的 TLS / WAF 连通性探针
├── src/                               # 旧 .NET WPF 代码（历史存档，不再构建）
├── build.sh / build.ps1               # 桌面端构建入口（macOS/Linux / Windows）
├── dev.sh                             # 开发调试入口
├── LICENSE                            # AGPL-3.0
└── README.md
```

技术栈：Tauri 2、Vue 3.5、Vite 8、TypeScript 6、Rust（edition 2024）、
reqwest 0.12（rustls）、tokio 1、axum 0.8。

---

## 📜 许可证

本项目以 **GNU Affero General Public License v3.0** 发布，详见 [LICENSE](LICENSE)。

```
Copyright (C) 2026  Yi Yuan（原始作者，https://github.com/huaotem-bot/GeZi-downloader）
Copyright (C) 2026  princeofdream <princeofdream@outlook.com>（本 fork 的修改部分）
```

AGPL-3.0 要求：任何分发（含修改版）都必须同样以 AGPL-3.0 开源，并提供完整源代码。

---

## ⚠️ 免责声明

1. 本项目**仅供学习与技术研究**使用。
2. 本项目通过调用**网盘的非公开接口**实现功能，可能随服务端变更而失效。
3. 请勿将本软件用于**商业用途**，或用于**侵犯他人版权 / 违反服务条款**的行为。
4. 使用者应自行承担因使用本软件产生的一切后果，作者不承担任何责任。
5. 下载的内容版权归原权利人所有，请遵守相关法律法规。

---

## 🙏 致谢

感谢原作者 **Yi Yuan** 与上游项目 [huaotem-bot/GeZi-downloader](https://github.com/huaotem-bot/GeZi-downloader)，
本仓库继承了其绝大部分代码与产品设计。

---

## ☕ 赞赏支持

如果这个项目对你有帮助，欢迎请作者喝杯咖啡 ☕

<p align="center">
  <img src="wepay.jpg" width="260" alt="微信赞赏码">
</p>
