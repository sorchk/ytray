# YTray Linux 桌面版

YTray 的 Linux 桌面版：管理本机的浏览器实例，把两个 MCP 端点暴露给外部的 Agent，
并在系统托盘里给出快捷入口。

---

## 1. 概览

YTray 原本只有 Windows 与 macOS 两个桌面端。Linux 桌面版把同一套能力搬到 Linux 上，
由三部分组成：

| 部分 | 位置 | 说明 |
| --- | --- | --- |
| Rust 核心 | `linux/core`（crate `ytray-core`） | 与界面解耦：运行时发现、实例存储与启停、两个 MCP 端点、托盘、自启、日志、自更新核心逻辑 |
| Tauri 壳 | `linux/src-tauri`（crate `ytray-app`） | 窗口、托盘、`invoke` 命令入口 |
| React 前端 | `linux/src` | 运行时、实例、代理、设置四个页面 |

Linux 端与 macOS / Windows 端共享同一份 MCP 工具契约文件 `contracts/mcp-tools.json`，
三端的工具名、描述、输入 schema 与只读标记不允许漂移。

**阶段划分**

* **阶段一（已交付）**：Rust 核心 + 两个 MCP 端点 + Tauri 壳 + React 前端 + CI 流水线。
* **阶段二（已实现，待 0.3.6 首次发布）**：发布流水线与签名（OSS `latest.json` 收录 Linux 资产、
  AppImage 资产签名）的**代码已全部合入仓库** ——
  `script/prepare-release-assets.py` 与 `script/prepare-release-index.sh` 已产出并校验 Linux 的
  AppImage 与 deb 条目，`script/sign-appcasts.py` 已给 Linux 资产写 Ed25519 签名，
  `script/verify-release-cdn.sh` 已把 `linux` 纳入期望平台，`.github/workflows/release.yml`
  已有 `linux` job。应用内更新的**核心逻辑**
  （清单校验、Ed25519 验签、SHA-256 校验、下载、原子替换）已在 core 层实现并有自动测试，
  但**应用侧尚未接线** —— 应用里只在托盘菜单提示新版本并引导到发布页，下载与替换没有接到任何
  命令或界面，因此不存在「设置 → YTray 更新」这样的入口。官方安装包要等
  0.3.6 发布后才会出现在官网与 OSS 清单；在此之前线上清单还没有 Linux 资产，
  所以端到端地下载安装一个更新当前不可用。详见「已知限制」。

---

## 2. 系统要求

* **操作系统**：Ubuntu 24.04+ / Debian 12+ / Fedora 41+。
* **必需依赖**：`webkit2gtk-4.1`（WebKitGTK 渲染前端）与 `libayatana-appindicator3`（托盘图标）。
* **Ubuntu 22.04 不支持**：该版本的软件源里没有 `webkit2gtk-4.1`，Tauri 2 无法构建与运行。
* **仅 x86_64**：阶段一没有覆盖 arm64（镜像也没有 `linux-arm64` 的托管运行时产物）。

---

## 3. 依赖安装

Debian / Ubuntu（apt）：

```bash
sudo apt-get update
sudo apt-get install -y \
  libwebkit2gtk-4.1-dev libayatana-appindicator3-dev libxdo-dev librsvg2-dev \
  build-essential pkg-config
```

Fedora（dnf）：

```bash
sudo dnf install -y \
  webkit2gtk4.1-devel libayatana-appindicator3-devel libxdo-devel librsvg2-devel \
  gcc pkgconf-pkg-config
```

打包 AppImage 时还需要 FUSE 运行时（Ubuntu 24.04 上叫 `libfuse2t64`，旧版本叫 `libfuse2`）：

```bash
sudo apt-get install -y libfuse2t64 || sudo apt-get install -y libfuse2
```

---

## 4. GNOME 托盘

GNOME 桌面默认不显示传统托盘图标，必须先安装 **AppIndicator** 扩展，YTray 的托盘菜单才会出现：

```bash
# Ubuntu / Debian
sudo apt-get install -y gnome-shell-extension-appindicator
# Fedora
sudo dnf install -y gnome-shell-extension-appindicator
```

安装后需要重新加载 GNOME Shell（<kbd>Alt</kbd>+<kbd>F2</kbd> 输入 `r`）或注销重登。
没有该扩展时，YTray 窗口仍可正常使用，只是没有托盘图标。

---

## 5. 安装

安装包的获取方式见 [5.3 获取安装包](#53-获取安装包)。

### 5.1 AppImage（推荐）

```bash
chmod +x YTray-<version>-linux-amd64.AppImage
./YTray-<version>-linux-amd64.AppImage
```

AppImage 免安装，删掉文件即完成卸载，也是**未来**应用内自动更新面向的形态（当前需手动替换）。

### 5.2 deb

```bash
sudo apt-get install -y ./YTray-<version>-linux-amd64.deb
```

> **deb 安装由系统包管理器接管，不提供应用内更新**；AppImage 当前也**尚未接入**应用内下载安装
> （托盘菜单只提示新版本并引导到发布页），需要手动替换 AppImage 文件更新。deb 安装的用户请通过
> 系统包管理器（apt / dnf）升级。

### 5.3 获取安装包

Linux 桌面版提供两种安装包，文件名里的 `<version>` 为版本号（例如 `0.3.6`）：

| 安装包 | 文件名 |
| --- | --- |
| AppImage（推荐） | `YTray-<version>-linux-amd64.AppImage` |
| deb（由系统包管理器安装） | `YTray-<version>-linux-amd64.deb` |

**官方安装包自 0.3.6 发布起提供**；在 0.3.6 发布之前，下面的清单与版本索引里还没有 Linux 资产。

获取入口（三者分工不同）：

* [GitHub Releases](https://github.com/yaklang/ytray/releases/latest) —— 面向人的入口：版本号、
  发布说明与全部资产；
* [发布清单 latest.json](https://aliyun-oss.yaklang.com/ytray/latest.json) —— **当前发布版本**的
  机器可读索引：版本号与每个资产的下载地址、文件大小、SHA-256，**应用内更新（未来接线后）**
  读的就是它；
* [Yaklang OSS 版本索引 releases.json](https://aliyun-oss.yaklang.com/ytray/releases.json) ——
  **全部历史版本**的机器可读索引（根 README 也在用它）：逐个版本给出发布时间与该版本的资产清单，
  用于回溯旧版本；当前版本的资产地址以 `latest.json` 为准。

下载后按上面的命令安装即可：

```bash
# AppImage
chmod +x YTray-<version>-linux-amd64.AppImage && ./YTray-<version>-linux-amd64.AppImage

# deb
sudo apt install ./YTray-<version>-linux-amd64.deb
```

---

## 6. 从源码构建

### 6.1 核心（Rust）

```bash
# 单元测试与契约测试
cargo test -p ytray-core --manifest-path linux/Cargo.toml
# 只跑 MCP 契约测试
cargo test -p ytray-core --manifest-path linux/Cargo.toml --test mcp_contract
```

### 6.2 前端与桌面壳

```bash
cd linux
npm install
npm run build
cd ..
npm --prefix linux run tauri build
```

* `linux/package.json` 里的 `tauri` 脚本就是 `"tauri"`，对应 devDependency
  `@tauri-apps/cli` 2.13.0，因此命令形式是 `npm --prefix linux run tauri build`。
* **npm 的 `--prefix` 必须放在 `run` 前面**：`npm --prefix linux run tauri build`
  才是对的；写成 `npm run tauri build --prefix linux` 不会把 `--prefix` 传给 tauri，
  构建会在错误的目录里进行。

### 6.3 开发环境的两个坑

1. **`rustdoc` 版本必须与 `rustc` 一致。** 如果 `rustc` 与 `rustdoc` 来自不同的安装
   （例如 `rustc` 是 rustup 装的、`rustdoc` 是系统 `/usr/bin/rustdoc`），doctest 阶段会报
   `-Z unstable-options flag must also be passed to enable the flag check-cfg`。
   解决办法是把 rustup 的完整 toolchain 放到 `PATH` 前面：

   ```bash
   export RUSTUP_HOME="$HOME/.rustup"
   export CARGO_HOME="$HOME/.cargo"
   export PATH="$RUSTUP_HOME/toolchains/stable-$(uname -m)-unknown-linux-gnu/bin:$PATH"
   ```

2. **`~/.npm` 只读的环境需要换缓存目录。** 某些受限环境的家目录是只读的，npm 写缓存会失败：

   ```bash
   export npm_config_cache="$PWD/../.npm-cache"
   ```

---

## 7. 开机自启

自启动用的是标准 XDG 桌面条目：

```
<config_home>/autostart/ytray.desktop      # 默认 ~/.config/autostart/ytray.desktop
```

* `config_home` 取 `XDG_CONFIG_HOME`，未设置时为 `~/.config`。
* 条目内容是普通的 `[Desktop Entry]`，包含 `Type=Application`、`Exec=<绝对路径>` 与
  `X-GNOME-Autostart-enabled=true`。
* 关闭自启动 = 删除这个条目文件。
* 状态是三态：`Enabled` / `Disabled` / `Unavailable`（目录不可写或条目状态未知时为 `Unavailable`）。

> **已知限制**：状态判定**只看条目文件是否存在**，不读条目里的 `X-GNOME-Autostart-enabled`。
> GNOME 在设置里关闭自启动时会保留文件、只把该字段改写为 `false`，此时 YTray 仍会显示
> "已开启"。另外，AppImage 场景下自启动指向的是 AppImage 解包后的临时路径（见「已知限制」）。

---

## 8. MCP 端点

Linux 端同时提供两个 MCP 端点，都只监听回环地址 `127.0.0.1`，都只接受 `POST /mcp`，
请求体是 JSON-RPC 2.0，支持 `initialize` / `ping` / `tools/list` / `tools/call` 四个方法。

### 8.1 实例管理端点：`http://127.0.0.1:19222/mcp`

管理浏览器运行时与实例，**不需要鉴权**，但会校验 `Host` 与 `Origin` 头。

| 工具 | 作用 |
| --- | --- |
| `list_browser_runtimes` | 列出已发现的浏览器运行时 |
| `list_browser_instances` | 列出浏览器实例 |
| `open_browser_instance` | 打开一个浏览器实例 |
| `focus_browser_instance` | 聚焦一个运行中的实例 |
| `stop_browser_instance` | 停止一个运行中的实例 |

### 8.2 浏览器页面端点：`http://127.0.0.1:51373/mcp`

读取与操作运行中实例的页面，**需要 Bearer 令牌**：

```bash
curl -s http://127.0.0.1:51373/mcp \
  -H 'Authorization: Bearer <token>' \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
```

| 工具 | 作用 |
| --- | --- |
| `list_instances` | 列出可供页面控制的实例 |
| `get_cdp_info` | 读取实例的 CDP 信息 |
| `get_page_content` | 读取页面内容 |
| `evaluate_javascript` | 在页面里执行 JavaScript |

* 令牌文件在 `<data_dir>/token`，即默认的 `~/.local/share/ytray/token`。
* 令牌是 32 字节随机数的 **base64** 文本，文件权限 **0600**，目录权限 0700。
* 页面端点**只存在于 Linux 与 macOS**；Windows 版只有实例端 `19222`。
* 跨端共享的契约文件 `contracts/mcp-tools.json` 只覆盖**实例段**在三端的一致性，
  页面段只有 Linux 与 macOS 两端。

---

## 9. 已知限制

下面每一条都是当前代码的**真实行为**，不是待办清单。与**发布 / 阶段二**相关的条目在 **0.3.6 发布
（线上 `latest.json` 出现 Linux 资产）**前不会改变；关于应用内更新的条目不受这一约束，它说的是
应用侧是否接线。

### 9.1 语义与行为

1. **自启动状态只看"文件是否存在"。** GNOME 关闭自启动时会保留
   `<config_home>/autostart/ytray.desktop` 并把 `X-GNOME-Autostart-enabled` 改写为
   `false`，而 YTray 只判断条目文件是否存在 → 会误报"已开启"。
2. **自启动状态与 macOS 的 `SMAppService.mainApp.status` 语义不同。** macOS 有
   `.requiresApproval`、且非打包构建直接拒绝修改；Linux 版是三态
   `Enabled / Disabled / Unavailable`，两者不可直接对照。
3. **查询自启动状态有副作用。** 读取状态会创建 `<config_home>/autostart` 目录，
   并短暂写入一个 `.ytray-autostart-probe-<pid>-<nanos>` 探针文件。
4. **实时代理凭据无法在界面里修改。** core 的 `LaunchSettings.proxy_password` 标记为
   `#[serde(skip)]`，前端既读不到也写不进；而 `preset_proxy_password` 是普通字段，
   会**以明文进入 settings 快照**（这一点与 macOS 相同）。
5. **托管运行时安装未暴露为 Tauri 命令。** 前端「运行时」页只能列出已发现的运行时、
   设置默认项，**不能**在本版里安装 Chrome for Testing（core 内部有安装器，
   但界面没有入口）。
6. **代理连通性检测未实现。** core 没有对应能力，前端不提供该按钮；设置页「检查目标」
   里的地址只会被**保存**，Linux 端不会发起任何检测（macOS 有 `ProxyConnectivityChecker`）。
7. **AppImage 与自启动的路径问题。** `current_executable()` 在 AppImage 下返回的是解包后的
   临时路径（每次运行都不同），因此壳层改用 `set_autostart_with_executable` +
   `app.path().executable_path()`；即便如此，**AppImage 场景下自启动指向的是解包路径，
   不可靠**。
8. **MCP 页面端点（51373）在 Windows 版不存在。** Windows 只有实例端 19222；
   跨端契约文件只覆盖实例段的三端一致性，页面段只有 Linux 与 macOS。
9. **macOS 实例段的 `inputSchema` / `annotations` 未在 macOS 机器上校验。**
   macOS 的 `MCPServer.tools` 是 private，契约测试只能在 Linux 侧单向校验 macOS 段，
   这是已知的覆盖缺口。
10. **macOS / Windows 的契约测试用例本机从未编译过**（本机没有 Swift / .NET 环境）。
    它们会随各自 CI 的首次运行而执行，可能需要小幅修正（Swift `JSONSerialization` 的
    规范化细节、C# `JToken` 的重载选择）。
    ——**2026-12-12 更新**：PR `sorchk/ytray#1` 触发了两端的首次真实 CI 运行，
    **macOS 与 Windows 工作流均一次通过**，无需修正。

### 9.2 平台与构建

11. **需要 `webkit2gtk-4.1` 与 `libayatana-appindicator3`**（Tauri 2 的 Linux 依赖）；
    **Ubuntu 22.04 不支持**，因为缺 `webkit2gtk-4.1`。
12. **GNOME 桌面需要安装 AppIndicator 扩展**（如 `gnome-shell-extension-appindicator`）
    才有托盘图标。
13. **仅 x86_64。** 阶段一没有覆盖 arm64。
14. **deb 安装由系统包管理器接管，不提供应用内更新。** AppImage 的应用内下载安装**尚未接线**，
    当前需手动替换文件更新（见 9.5 第 22 条）。
15. **开发机的 Rust 工具链限制。** 本机 `rustc` 是 1.100.1，而 `/usr/bin/rustdoc` 是 1.75，
    必须先 `export PATH="$RUSTUP_HOME/toolchains/stable-aarch64-unknown-linux-gnu/bin:$PATH"`，
    否则 doctest 阶段报 `-Z unstable-options flag must also be passed to enable the flag check-cfg`。
16. **`~/.npm` 在本机是只读的**，前端构建需要
    `export npm_config_cache="$PWD/../.npm-cache"`。

### 9.3 发布流水线（阶段二）的现状

17. 线上 `latest.json` 在 0.3.6 发布前**还没有 Linux 资产** —— 发布流水线已能产出并校验
    Linux 的 AppImage/deb 条目（`script/prepare-release-assets.py`、`script/prepare-release-index.sh`），
    发布后生效。其中清单的**必备项只有 `linux:amd64:appimage`**；`deb` 在白名单内
    （`kind` 允许 `deb`），但**不是必备项**。
18. `prepare-release-assets.py` / `sign-appcasts.py` **已支持** Linux 资产并写 `signature` 字段 →
    Linux 的应用内更新**需要两个前提**：应用侧接线下载/替换（**当前尚未接线**）+
    0.3.6 发布后线上清单含 Linux 资产与签名。
19. `verify-release-cdn.sh` **已把 `linux` 纳入期望平台**（`SUPPORTED_PLATFORMS`，
    发布流水线以 `EXPECTED_PLATFORMS` 传入）。

### 9.4 其它

20. **「自动连接 Yakit」未实现。** Linux 端没有 macOS / Windows 的 Yakit 集成，
    该开关在 Linux 上被禁用。

### 9.5 发布与获取

21. **官方 Linux 安装包（AppImage / deb）自 0.3.6 发布起提供**；在此之前，
    官网下载区与 OSS `latest.json` 里没有 Linux 资产。
22. **Linux 应用内更新尚未接线。** core 层已实现清单校验、Ed25519 验签、下载与原子替换，
    但应用里**只在托盘菜单提示新版本并引导到发布页**，下载与替换没有接到任何命令或界面，
    **不存在**「设置 → YTray 更新」入口；AppImage 需手动替换文件更新，deb 由系统包管理器接管。
23. **Linux 安装包不内置 Yakit Browser Agent。** macOS / Windows 的安装包内置该插件，Linux 的
    AppImage / deb **不内置**。Linux 上的浏览器插件由用户自行安装，经 Yak 引擎扩展通道
    （`ws://127.0.0.1:64333/extension`）工作；实例也可挂载已解包的扩展目录（core 已支持）。

---

## 10. 验收记录

下表逐条对应设计文档 spec §10 的 7 条验收标准，标注阶段一能验证到什么程度。

| # | 验收项 | 验证级别 | 说明 |
| --- | --- | --- | --- |
| 1 | 安装 AppImage 并启动、托盘图标可见 | **CI 自动测试** | 打包在 CI（`ubuntu-24.04`）里跑；**2026-12-12 已实跑通过**，产出 `YTray-0.3.6-linux-amd64.AppImage` 与 `YTray-0.3.6-linux-amd64.deb`（deb 依赖 `libayatana-appindicator3-1`、`libwebkit2gtk-4.1-0`、`libgtk-3-0`）；**启动与托盘图标仍需人工确认**（CI 无桌面会话，本机是 aarch64 无法执行 amd64 产物） |
| 2 | 发现 / 安装运行时 | **本机自动测试（部分）** | 运行时的**发现**逻辑在 `cargo test` 层有覆盖；**安装**依赖网络镜像，CI 里可选跑；界面上的安装入口本期没有（见 9.1 第 5 条） |
| 3 | 新建实例、独立 profile 与端口、代理生效、插件加载、可聚焦可停止并保留历史 | **本机自动测试（部分）** | core 层有测试；真机启停需要浏览器二进制与图形环境，需人工 |
| 4 | `curl` 两个 MCP 端点 | **本机自动测试（部分）** | core 层有本地测试服务器用例（`initialize` / `ping` / `tools/list` / `tools/call`、Host/Origin 校验、Bearer 鉴权）；对**运行中实例**的真机 curl 需要先启动实例，需人工 |
| 5 | 开机自启 | **本机自动测试（部分）** | core 层覆盖条目落盘、文件权限与三态；桌面环境实际行为（重启后托盘自动出现）需人工 |
| 6 | 检查更新并完成 AppImage 自更新 | **本机自动测试（部分）** | core 层覆盖清单校验、Ed25519 验签、SHA-256 校验与替换（验签或校验失败必须中止并保留旧版本）；端到端**需要两个前提**：应用侧接线下载/替换（**当前尚未接线**）+ 0.3.6 发布后线上清单含 Linux 资产与签名 |
| 7 | 三端 MCP 契约测试通过 | **CI 自动测试** | Linux 侧契约测试在 `cargo test -p ytray-core --test mcp_contract` 中；macOS / Windows 的用例随各自 CI 首次运行（见 9.1 第 9、10 条）——**2026-12-12 三端工作流均已真实运行并通过** |

---

## 11. 数据与配置目录

全部遵循 XDG（`XDG_CONFIG_HOME` / `XDG_DATA_HOME`），并支持从旧的 `~/.ytray` 目录迁移。

| 用途 | 路径 |
| --- | --- |
| 配置 | `~/.config/ytray/settings.json` |
| 代理凭据 | `~/.config/ytray/settings.json.credentials` |
| 实例历史 | `~/.local/share/ytray/instances.json` |
| 实例 profile | `~/.local/share/ytray/Profiles/<uuid>/` |
| 托管运行时 | `~/.local/share/ytray/Runtimes/chrome-linux64/` |
| MCP 页面端令牌 | `~/.local/share/ytray/token` |
| 诊断日志 | `~/.local/share/ytray/logs/` |
| 开机自启条目 | `~/.config/autostart/ytray.desktop` |

---

## 12. 目录结构

```
linux/
├── Cargo.toml              # cargo workspace（members: core + src-tauri）
├── core/                   # crate ytray-core：与界面解耦的核心
│   ├── src/                # runtime/ instances/ mcp/ autostart.rs update.rs …
│   └── tests/              # mcp_contract.rs：跨端契约 + 文档一致性测试
├── src-tauri/              # crate ytray-app：Tauri 壳（窗口、托盘、invoke）
├── src/                    # React 前端（运行时 / 实例 / 代理 / 设置）
├── package.json
└── README.md
```
