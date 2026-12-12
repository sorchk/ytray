# YTray Linux 桌面版（第三套实现）设计文档

- 日期：2026-12-11
- 状态：已确认技术栈与首版范围，待评审后进入实施计划
- 关联决策：技术栈选 **Tauri v2 + React**；首版 **不包含原生电脑控制**

---

## 1. 背景

仓库当前有两套彼此独立的原生桌面实现，没有任何跨平台共享核心库：

| 实现 | 技术栈 | 打包 | 平台耦合点 |
| --- | --- | --- | --- |
| `darwin/` | Swift + AppKit/SwiftUI + Sparkle | DMG | SMAppService/AppKit 托盘、AX 树、Sparkle |
| `windows/` | C# + WPF + WinSparkle | Setup.exe | 注册表 Run 项、Win32/UIAutomation |

发布流水线（`.github/workflows/release.yml`）只有 `macos` 与 `windows` 两个产物 job，`ubuntu-latest` 仅用于组装发布索引。官网与 README 的下载表也只列 macOS 与 Windows。

仓库中**已有**可在 Linux 复用的资产：

- `browser-extension/`：Chromium/Firefox 扩展（React 19 + TypeScript + WXT）
- `browser-extension/native-host/install.sh`：Linux 下注册 Native Messaging host
- `site/`：Next.js 官网 + React/Tailwind v4/shadcn/ui 设计语言
- `script/prepare-release-assets.py`、`script/prepare-release-index.sh`：发布资产与 OSS 索引生成（含 SHA-256 校验、按平台与架构选包）
- Yak OSS 镜像 `https://aliyun-oss.yaklang.com/browsers/chrome/manifest.json`：**已含 linux-x64 产物**

---

## 2. 目标与范围

### 2.1 v1 目标

在 Linux 上提供与 macOS/Windows 对等的**浏览器隔离实例管理**能力：运行时管理、实例生命周期、托盘与主界面、开机自启、对外 MCP 工具（实例管理 + 浏览器页面两个端点），并进入现有发布流水线。

### 2.2 v1 范围（做）

1. **运行时发现**：扫描宿主已装的 Chrome / Chromium / Edge（含 snap、flatpak 安装形态），识别版本与架构；支持用户手动添加本地可执行文件路径。
2. **托管 Chrome for Testing**：复用 Yak 镜像同一份 manifest，下载 `linux-x64` zip、校验 SHA-256、解压到托管目录、事务式替换、卸载。
3. **实例生命周期**：新建 / 聚焦 / 停止；每个实例独立 profile、独立 CDP 端口、代理、插件加载、身份色与启动参数隔离；停止后保留历史。
4. **托盘与主窗口**：运行时、实例、代理、设置四个页面。
5. **开机自启**：写入 `~/.config/autostart/*.desktop`。
6. **MCP 端点**：`19222`（实例管理，5 个工具）、`51373`（浏览器页面，4 个工具），语义与 macOS 完全一致。
7. **诊断日志**：沿用 `DiagnosticLog` 的事件名与结构化行语义，写入本地文件。
8. **打包与发布**：AppImage（第一公民，带自更新）+ deb；接入现有 OSS 发布索引与官网下载表。

### 2.3 v1 明确不做

- **原生电脑控制 13 个工具**（macOS 的 `/system/mcp`：list_apps / list_windows / launch_app / activate_window / check_permissions / get_window_state / get_desktop_state / click / type_text / press_key / scroll / system_status / end_session）。Linux 无 AX 等价物，需 AT-SPI + XTest/Wayland portal 的原生绑定，单列阶段三。
- **linux-arm64**：Yak 镜像当前只有 `linux-x64` 产物，无 arm64 归档。
- 代理认证的独立扩展实现：认证依赖 Yakit Browser Agent（Chromium 扩展，`chrome-enterprise` 变体），跨平台可用，Linux 上通过 `--load-extension` 加载，无需额外适配。

---

## 3. 技术选型

**选定：Tauri v2 + React 19 + TypeScript**，Rust 承载全部核心逻辑，前端复用 `site/` 的设计语言。

理由：

- 仓库现有前端资产（React 19 + TS + Tailwind v4 + shadcn/ui）可直接迁移到 Linux 前端；界面风格天然一致。
- MCP（JSON-RPC over HTTP）与 CDP（WebSocket）两个协议在三端一致，可在 Rust 侧用 `axum` + `tokio-tungstenite` 一次实现，三端共享同一份工具契约。
- 常驻内存与安装体积显著低于 Electron，符合托盘常驻工具的定位。
- 发布基础设施（OSS 索引、SHA-256 校验、官网下载表）可直接复用。

代价（已知并接受）：

- 需要 Rust 工具链，团队新增一门语言。
- Linux 系统依赖硬门槛：`webkit2gtk-4.1`（见 §4）。
- Tauri 官方 updater 在 Linux 只产 AppImage，因此自更新以 AppImage 为准（见 §11）。
- WebKitGTK 版本随发行版不同，UI 渲染存在差异，需多发行版验收。

被否方案：

- **Electron + TS**：与仓库栈契合度最高、开发最快，但常驻内存 150–300 MB、安装包约 120 MB，作为常驻托盘工具过重。
- **GTK4 / libadwaita**：最原生最轻，但脱离现有 TS 生态，界面需完全重写，且无内建打包与更新链路。

---

## 4. 平台基线与系统依赖

| 项 | 值 |
| --- | --- |
| 发行版基线 | Ubuntu 24.04+（Noble）、Debian 12+（Bookworm）、Fedora 41+ |
| 不支持 | Ubuntu 22.04（仅 webkit2gtk-4.0）、任何非 x86_64 |
| 显示协议 | X11 与 Wayland 均可运行（WebKitGTK 原生支持）；v1 无原生桌面控制，故不承诺差异 |
| 构建依赖 | `libwebkit2gtk-4.1-dev`、`libayatana-appindicator3-dev`、`libxdo-dev`、`librsvg2-dev`、`build-essential`、`pkg-config`、`curl`/`wget`、`file` |
| 运行时依赖 | `libwebkit2gtk-4.1-0`、`libayatana-appindicator3-1`、`libxdo1`、`librsvg2-2` |

Ubuntu 22.04 装不上 `webkit2gtk-4.1`，这是硬门槛，README 与官网必须写明。

---

## 5. 架构总览

单进程应用：Tauri 主进程（Rust）承载 UI 与全部核心逻辑，另拉起被管理的 Chrome for Testing / 系统浏览器子进程。

```
┌──────────────────────── YTray (Tauri / Rust) ────────────────────────┐
│  React 前端 (WebKitGTK)  ──invoke──▶  Rust 核心                       │
│                                        ├─ runtime/  发现·安装·校验      │
│                                        ├─ instance/ 存储·启动·停止      │
│                                        ├─ mcp/      19222 · 51373       │
│                                        ├─ cdp/      WebSocket 客户端     │
│                                        ├─ tray / autostart / update     │
│                                        └─ diagnostics                   │
└───────────────┬──────────────────────────────────────────────────────┘
                │ 子进程 + 回环 CDP 端口
                ▼
      Chrome for Testing (托管) / 宿主系统浏览器
```

### 5.1 进程与端口

- MCP 实例管理端点：`http://127.0.0.1:19222/mcp`
- MCP 浏览器页面端点：`http://127.0.0.1:51373/mcp`
- 两个端点仅监听 `127.0.0.1`，请求校验 `Host`/`Origin`，页面端点额外校验 Bearer 令牌（与 macOS 一致）
- 每个浏览器实例分配一个独立回环调试端口（配置默认 9222 起分配，可用 `LaunchSettings.debugPort` 覆盖）

### 5.2 目录结构

```
linux/
├── Cargo.toml                # cargo workspace 根（members: core + src-tauri）
├── core/                     # crate ytray-core：与 GUI 解耦，可在本机 cargo test
│   ├── Cargo.toml
│   ├── src/
│   │   ├── runtime/          # discovery.rs installer.rs mirror.rs
│   │   ├── instances.rs      # 实例存储
│   │   ├── launcher.rs       # 实例启动、停止
│   │   ├── mcp/              # instance_server.rs page_server.rs mod.rs（工具定义）
│   │   ├── cdp.rs            # CDP 客户端
│   │   ├── tray.rs
│   │   ├── autostart.rs
│   │   ├── update.rs
│   │   └── diagnostics.rs
│   └── tests/                # mcp_contract.rs：跨端工具契约 + 文档一致性测试
├── src-tauri/                # crate ytray-app：Tauri 壳
│   ├── Cargo.toml
│   ├── tauri.conf.json
│   ├── capabilities/
│   └── src/
│       ├── main.rs            # Tauri 入口、托盘、窗口
│       ├── commands.rs        # invoke 入口
│       ├── lib.rs
│       └── tray.rs
├── src/                      # React 前端（WebKitGTK）
│   ├── pages/                # runtimes.tsx instances.tsx proxy.tsx settings.tsx
│   ├── components/
│   ├── lib/                  # 与 site 共享的设计 token 与 MCP 配置视图
│   └── main.tsx
├── package.json
└── README.md
```

---

## 6. 核心模块设计

### 6.1 运行时发现（`core/runtime/discovery.rs`）

macOS 扫 `.app` 包，Linux 改为按候选路径表探测：

| 浏览器 | 候选路径 |
| --- | --- |
| Google Chrome | `/usr/bin/google-chrome`、`/opt/google/chrome/chrome`、`~/.local/share/flatpak/exports/bin/com.google.Chrome` |
| Chrome Beta | `/usr/bin/google-chrome-beta` |
| Chromium | `/usr/bin/chromium`、`/usr/bin/chromium-browser`、`/snap/bin/chromium`、`~/.local/share/flatpak/exports/bin/com.chromium.Chromium` |
| Microsoft Edge | `/usr/bin/microsoft-edge`、`/opt/microsoft/msedge/msedge`、`~/.local/share/flatpak/exports/bin/com.microsoft.Edge` |

- 命中后执行 `<exe> --version` 取版本号，解析出主版本与架构。
- 识别 `BrowserKind` 时须沿用 macOS 的"托管目录优先"规则：路径位于托管 `Runtimes/` 下的 Chrome for Testing 不得被误判为普通 Chrome（Windows 侧已修过同类 bug，见 CHANGELOG）。
- 快照来源 `RuntimeSource`：system / managed / custom。

### 6.2 托管运行时安装（`core/runtime/installer.rs`）

复用同一份 Yak 镜像 manifest（`schema_version=1`，`product=chrome-for-testing`）：

1. 拉取 manifest，按 `os=linux && arch=x64` 选条目；仅 `format=zip`。
2. 下载到临时文件，按条目 `sha256` 校验；失败即删除并报错。
3. 解压到临时目录，定位可执行文件 `chrome-linux64/chrome`（校验存在且可执行）。
4. 事务式替换到 `~/.local/share/ytray/Runtimes/chrome-linux64/`：目标在运行中则拒绝并保留旧版本。
5. 卸载只删除托管程序目录，保留实例历史与用户数据（对齐 macOS/Windows 语义）。

下载需展示真实百分比与已下载大小（对齐 macOS 的进度体验），并写诊断日志（`runtime.manifest` / `runtime.install`）。

### 6.3 实例存储与启动（`core/instance/`）

- 存储：`~/.local/share/ytray/instances.json`（实例列表 + 历史）、`~/.local/share/ytray/Profiles/<uuid>/`（每实例独立 profile）。
- 配置：`~/.config/ytray/settings.json`，字段与 macOS `LaunchSettings` 对齐（`configurationVersion = 5`，含 `defaultRuntimeID`、`profileRootPath`、`homeURL`、`proxyServer`/`proxyUsername`/`proxyPassword`、`presetProxy*`、`debugPort`、`restrictWebRTC`、`disableNotifications`、`ignoreCertificateErrors`、`useTestType`、`colorizeBrowserInstances`、`autoConnectYakit`、`additionalFlags`、`defaultPluginIDs`、`mcpAutoStart`）。
- 实例模型字段与 macOS `BrowserInstance` 一一对应：`id`、`name`、`runtimeID`、`runtimeName`、`runtimeVersion`、`runtimeKind`、`runtimeSource`、`mode`、`processID`、`debugPort`、`profilePath`、`startURL`、`startedAt`、`status`、`lastScreenshotPath`、`thumbnailPath`、`thumbnailUpdatedAt`、`lastPageTitle`、`lastPageURL`、`dockBadge`、`settingsSnapshot`、`pluginIDs`。
  - Linux 差异：`dockBadge` 无对应概念，改为**身份色**（沿用 A 橙 / B 蓝 / C 绿 / D 紫 / E 品红 / F 青绿 的顺序色板，见 `BrowserIdentityColor.swift`），Linux 以窗口标题前缀或 CDP 侧标记实现。
- 启动参数与 macOS `BrowserLauncher` 对齐：
  `--user-data-dir=<profile>`、`--remote-debugging-port=<port>`、`--no-first-run`、`--no-default-browser-check`、代理开启时 `--proxy-server=<proxy>` / 关闭时 `--no-proxy-server`、`--load-extension=<paths>`（仅 Chrome for Testing / Chromium / Edge，系统 Chrome 禁用本地插件）、需要恢复时 `--restore-last-session`、额外 `--additionalFlags`（沿用 macOS 的自定义参数防护：拒绝阻断性参数）。
- 停止实例：先优雅退出再强制终止，保留历史记录。
- **扩展与 Native Messaging**：仓库已把浏览器引擎通信默认路由到 Native Messaging（`browser-extension/native-host/install.sh` 已有 Linux 分支），Linux 版沿用该链路，不引入 HTTP 发现端点；Yakit 引擎识别靠扩展侧显式标识，与 macOS 保持一致。

### 6.4 MCP 服务（`core/mcp/`）

- 传输：HTTP POST + JSON-RPC，请求体形如 `{"jsonrpc":"2.0","id":…,"method":"tools/call","params":{…}}`；响应为 JSON-RPC 结果对象，失败用 `invalidArguments` / `unavailable` 两类错误（对齐 macOS `YTrayMCPService`）。
- 方法：`initialize`、`ping`、`tools/list`、`tools/call`。
- 工具清单（与 macOS 完全同名同义）：

  | 端点 | 工具 |
  | --- | --- |
  | `19222` 实例管理 | `list_browser_runtimes`、`list_browser_instances`、`open_browser_instance`、`focus_browser_instance`、`stop_browser_instance` |
  | `51373` 浏览器页面 | `list_instances`、`get_cdp_info`、`get_page_content`、`evaluate_javascript` |

- 契约文件：新增仓库共享目录 `contracts/mcp-tools.json`，声明每个工具的 name / description / 输入 schema / 是否只读。三端（macOS / Windows / Linux）各自跑契约测试，确保工具面不漂移。这是 v1 范围内唯一的三端协同改动。
- `evaluate_javascript` 与 `get_page_content` 通过 CDP 客户端实现。

### 6.5 CDP 客户端（`core/cdp/client.rs`）

- `tokio-tungstenite` 连接 `ws://127.0.0.1:<debugPort>/devtools/browser/<id>`，用 `Target.getTargets` / `Target.attachToTarget` 找到页面，再 `Runtime.evaluate` 取内容与执行脚本。
- 断线重连与实例进程退出要能被上层感知（用于把实例状态置为 `failed`）。

### 6.6 托盘、自启、更新

- **托盘**：`tauri-plugin` 的托盘能力 + `libayatana-appindicator`。GNOME 需用户安装 AppIndicator 扩展才能显示图标，README 需提示。菜单项动态变化后需重建菜单（Electron 的同类坑在 Tauri 不存在，但菜单刷新逻辑仍按事件驱动重建）。
- **开机自启**：写 `~/.config/autostart/ytray.desktop`（`[Desktop Entry] Type=Application Exec=<绝对路径> X-GNOME-Autostart-enabled=true`），取消时删除该文件。路径需取绝对路径（AppImage 场景取运行中的 AppImage 路径）。
- **自更新**：**不引入 `tauri-plugin-updater`**，改为自研薄层，与 Windows 端保持同一安全基线：
  1. 读现有 OSS `latest.json`（`https://aliyun-oss.yaklang.com/ytray/latest.json`，Windows 端 `AppUpdateService.ManifestUrl` 用同一地址），按 `platform=linux && architecture=amd64 && kind=appimage` 选包；
  2. 用仓库内同一把 Ed25519 公钥（`resources/updates/ed25519-public-key.txt`，与 Sparkle / WinSparkle 共用）校验资产签名——签名由发布流水线用 CI 私钥 `YTRAY_UPDATE_PRIVATE_KEY` 生成；
  3. 再校验资产 SHA-256 与 size，任一不符即中止并保留旧版本；
  4. 下载到临时文件后原子替换当前 AppImage 并重启。
  这样三端共用同一份发布索引与验签逻辑。deb 安装的用户不提供应用内更新（提示改用 AppImage）。

### 6.7 诊断日志（`core/diagnostics.rs`）

事件名沿用 macOS 语义：`runtime.manifest`、`runtime.install`、`instance.launch`、`mcp.request`、`proxy.check` 等；输出到 `~/.local/share/ytray/logs/ytray-YYYY-MM-DD.log`，滚动保留最近若干天。

---

## 7. 前端

- 技术：React 19 + TypeScript + Vite + Tailwind v4 + shadcn/ui，与 `site/` 同源；设计 token 抽到共享包，避免 Linux 界面自成一套风格。
- 页面：
  - **运行时**：发现列表、安装/卸载 Chrome for Testing、添加本地运行时、设为默认。
  - **实例**：新建实例（选运行时、代理、插件、身份色）、运行中列表、聚焦、停止、历史。
  - **代理**：预设与规范化（`http://127.0.0.1:8083` 默认预设）、连通性检测、账号密码保存（沿用 macOS 的凭据存储语义，Linux 用 keyring 或受限权限文件）。
  - **设置**：默认运行时、调试端口、自启开关、检查更新、诊断日志、MCP 配置展示。
- 前端与 Rust 之间只通过 Tauri `invoke` 通信，不直接读文件。

---

## 8. 数据目录

| 用途 | 路径 |
| --- | --- |
| 配置 | `~/.config/ytray/settings.json` |
| 实例历史 | `~/.local/share/ytray/instances.json` |
| 实例 profile | `~/.local/share/ytray/Profiles/<uuid>/` |
| 托管运行时 | `~/.local/share/ytray/Runtimes/chrome-linux64/` |
| 日志 | `~/.local/share/ytray/logs/` |
| 开机自启 | `~/.config/autostart/ytray.desktop` |

全部遵循 XDG（`XDG_CONFIG_HOME` / `XDG_DATA_HOME`），并尊重 `~/.config/ytray` 的迁移逻辑（参考 macOS 的 `configurationVersion` 迁移机制）。

---

## 9. 打包与发布

1. `pnpm tauri build --bundles appimage,deb` 产出 AppImage 与 deb，文件名对齐现有约定 `YTray-<version>-linux-amd64.AppImage` / `YTray-<version>-linux-amd64.deb`。
2. `script/prepare-release-assets.py`（当前硬编码 4 个资产：darwin/arm64/dmg、darwin/amd64/dmg、windows/amd64/setup、windows/386/setup）需追加 Linux 资产：`platform=linux`、`architecture=amd64`、`kind=appimage|deb`，参与 SHA-256 校验、`.sha256.txt` 旁车文件与 `manifest.json` 生成。
3. `script/prepare-release-index.sh` **必须改**：其 jq 校验硬编码 `.assets | length == 4`、资产集合必须恰为 `darwin:amd64:dmg / darwin:arm64:dmg / windows:386:setup / windows:amd64:setup`、`platform` 只允许 `darwin|windows`、`kind` 只允许 `dmg|setup`。需放宽为允许 `platform=linux`、`architecture=amd64`、`kind=appimage|deb`，并把"数量必须为 4"改成按平台推导（例如 darwin 2 + windows 2 + linux 1~2）。索引拼接与不可变槽位逻辑本身无需改动，`latest.json` 会自然带上 Linux 条目。
4. `script/sign-appcasts.py`（当前硬编码 4 个资产，只产出 macOS/Windows 的 Sparkle/WinSparkle appcast）需为 Linux 资产生成 Ed25519 签名：签名内容与 macOS/Windows 一致（对 payload 原始字节 `pkeyutl -sign -rawin`），结果以 `signature` 字段写入 `manifest.json` 的对应 asset（Linux 端不解析 appcast XML，直接用该字段 + `resources/updates/ed25519-public-key.txt` 验签）。私钥仍来自 CI secret `YTRAY_UPDATE_PRIVATE_KEY`。
5. `.github/workflows/release.yml` 增加 `linux` job：runner `ubuntu-24.04`，安装 §4 构建依赖，`pnpm tauri build`，把 AppImage 与 deb 作为 artifact 传到汇总 job，由 `prepare-release-assets.py` / `sign-appcasts.py` / `prepare-release-index.sh` 统一收集后上传 OSS。
6. 官网与 README 下载表补 Linux 行（AppImage 为主、deb 为辅），并写明基线 Ubuntu 24.04+/Debian 12+、仅 x86_64。
7. `script/verify-release-cdn.sh` 的资产校验需覆盖 Linux 条目。

---

## 10. 验收标准（v1）

1. Ubuntu 24.04 桌面环境可安装 AppImage 并启动，托盘图标可见（GNOME 需装 AppIndicator 扩展）。
2. 能发现系统 Chrome/Chromium/Edge；能从 Yak 镜像安装 Chrome for Testing（展示进度、SHA-256 校验通过、版本号正确），可卸载。
3. 新建实例：独立 profile、独立调试端口、代理生效、本地插件加载成功、身份色可见；可聚焦、可停止并保留历史。
4. `curl` 验证 `http://127.0.0.1:19222/mcp` 的 `initialize`/`ping`/`tools/list`/`tools/call` 正常；`http://127.0.0.1:51373/mcp` 可对指定实例取页面内容与执行 JS。
5. 开机自启开关生效（重启后托盘自动出现）。
6. 应用内可检查更新并完成 AppImage 自更新（Ed25519 验签或 SHA-256 校验失败时必须中止并保留旧版本）。
7. 三端 MCP 契约测试通过：`contracts/mcp-tools.json` 与各端 `tools/list` 输出一致。

---

## 11. 风险与对策

| 风险 | 影响 | 对策 |
| --- | --- | --- |
| Ubuntu 22.04 缺 webkit2gtk-4.1 | 无法安装 | 明确基线；官网与 README 顶部提示 |
| 镜像无 linux-arm64 | ARM 机器无法托管运行时 | v1 仅 x86_64；后续为镜像补 arm64 产物 |
| GNOME 无 AppIndicator 扩展 | 托盘不可见 | README 与首启引导提示安装扩展；另提供 `.desktop` 启动项 |
| WebKitGTK 版本差异 | UI 渲染不一致 | Ubuntu 24.04 与 Fedora 各做一次 UI 验收 |
| AppImage 在无 FUSE 环境不可运行 | 少数环境无法启动 | deb 作为备选；deb 内置运行时依赖说明 |
| MCP 端口与其他实例冲突 | 启动失败 | 启动前探测端口占用并给出明确提示（macOS 已有同类处理） |
| Rust 学习成本 | 交付节奏 | 阶段一先做 MCP + 实例管理的最小闭环，UI 后置 |

---

## 12. 阶段划分

- **阶段一（v1）**：Rust 核心 + React 界面 + 两个 MCP 端点 + 托盘/自启/日志。
- **阶段二（v1）**：AppImage/deb 打包、发布流水线、OSS 索引扩展、官网与文档、自更新。
- **阶段三（后续单独立项）**：原生电脑控制 13 工具 —— X11 走 AT-SPI（控件树，对应 macOS AX）+ XTest（输入注入与截图）；Wayland 走 `xdg-desktop-portal` RemoteDesktop，需用户逐次授权，能力降级需在 UI 与文档中明示。
- **阶段四（后续）**：三端契约测试常态化 + 官网 Linux 文档完善。

---

## 13. 参考

- macOS MCP 实现：`darwin/Sources/YTray/MCPServer.swift`、`darwin/Sources/YTray/YTrayMCPService.swift`
- macOS 运行时安装：`darwin/Sources/YTray/RuntimeInstaller.swift`（镜像 URL 在 `manifestURL`）
- macOS 启动参数：`darwin/Sources/YTray/BrowserLauncher.swift`
- 模型定义：`darwin/Sources/YTray/Models.swift`（`LaunchSettings.configurationVersion = 5`）
- Linux 扩展与 native host：`browser-extension/`、`browser-extension/native-host/install.sh`
- 发布脚本：`script/prepare-release-assets.py`、`script/prepare-release-index.sh`、`script/sign-appcasts.py`、`script/verify-release-cdn.sh`
- 更新验签：公钥 `resources/updates/ed25519-public-key.txt`；Windows 端 `windows/src/Core/AppUpdateService.cs`（`ManifestUrl`、sha256、WinSparkle 验签）；Sparkle 签名实现 `script/sign-appcasts.py`
- 工作流：`.github/workflows/release.yml`（macos / windows 产物 job + Ubuntu 组装索引）、`.github/workflows/windows.yml`
