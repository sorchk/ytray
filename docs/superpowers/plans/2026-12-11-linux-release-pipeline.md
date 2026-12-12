# Linux 发布流水线接入（AppImage + deb）Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use subagent-driven-development (recommended) or executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让现有 OSS 发布索引、GitHub Release 与官网下载表能容纳 Linux 的 AppImage 与 deb 产物，并让 Linux 客户端能用同一把 Ed25519 密钥完成验签更新。

**Architecture:** 沿用现有发布协议不动骨架：`script/prepare-release-assets.py` 收集产物 → `script/sign-appcasts.py` 签名并生成原生更新源 → `script/prepare-release-index.sh` 校验并写出 `latest.json` / `releases.json`。三处脚本当前把资产集合硬编码为 4 个（2 个 darwin/dmg + 2 个 windows/setup），本计划把集合扩展为"必须包含 darwin×2 + windows×2 + linux×1，其余条目走白名单"，并为 Linux 资产补上 `signature` 字段供客户端验签。deb 只进索引与 Release 附件，不参与应用内自更新（客户端只挑 `kind=appimage`）。

**Tech Stack:** Python 3（unittest）、Bash + jq、OpenSSL（Ed25519）、GitHub Actions。

**Spec:** `docs/superpowers/specs/2026-12-11-linux-desktop-design.md`（§9 打包与发布、§6.6 自更新）

## Global Constraints

- 产物文件名必须逐字为：`YTray-<version>-linux-amd64.AppImage`、`YTray-<version>-linux-amd64.deb`；macOS/Windows 现有文件名（`YTray-<version>-darwin-<arch>.dmg`、`YTray-<version>-windows-<arch>-setup.exe`）一个字符都不能改。
- 资产元组三件套固定为 `platform=linux`、`architecture=amd64`、`kind=appimage|deb`；架构只允许 `amd64`（镜像无 linux-arm64）。
- 索引不变量不得削弱：`schema_version == 1`、`product == "ytray"`、`sha256` 必须匹配 `^[a-f0-9]{64}$`、`size > 0`、`url` 必须以 `https://aliyun-oss.yaklang.com/ytray/<version>/` 开头、`filename` 不得含 `/` 或 `\`、不可覆盖已发布槽位、拒绝版本降级。
- 签名私钥只来自 CI secret `YTRAY_UPDATE_PRIVATE_KEY`；仓库内只保存公钥 `resources/updates/ed25519-public-key.txt`，任何代码不得内联私钥。
- macOS / Windows 的 appcast XML 结构、`sparkle:edSignature`、`sparkle:os`、`installerArguments=/SILENT /SP- /NORESTART /NOFORCECLOSEAPPLICATIONS /YTRAYAUTOUPDATE=1` 保持逐字不变。
- 测试命令固定：`python3 -m unittest discover -s script/tests -v` 与 `bash script/test-release-index.sh`。
- 本计划不触碰 `darwin/` 与 `windows/` 的任何源码。

## Review Focus

以下五类输入/失败模式在 spec 中有要求但没有专门测试覆盖，每个都要在下面的任务里补上对应断言：

1. **已发布槽位被覆盖 / 版本降级**：`prepare-release-index.sh` 必须在已有同版本且内容不同时拒绝，并且拒绝把 `latest` 降级（现由 `script/test-release-index.sh` 覆盖，Task 2 必须保留这些用例并新增 Linux 资产场景）。
2. **Linux 资产的摘要与大小写错**：文件名大小写必须是 `.AppImage`（不是 `.appimage`）、摘要必须与载荷一致、大小必须等于实际字节数，否则客户端下载后校验失败。
3. **签名与内嵌公钥不匹配**：CI 私钥与 `resources/updates/ed25519-public-key.txt` 不一致时必须报错中止，而不是产出无法验签的包（`sign-appcasts.py` 现有的公钥比对逻辑必须对新资产同样生效）。
4. **载荷被篡改后签名仍然发出**：签名流程必须先核对 payload 的 sha256/size 与 manifest 一致再签名，篡改后必须抛错。
5. **产物名路径穿越**：Linux 产物名由版本号拼成，版本号含 `/`、空格或 `..` 时不得写出目录外的文件（版本号正则由 `prepare-release-index.sh` 现有校验覆盖，新脚本需复用同一正则）。

---

### Task 1: 发布资产脚本收集 Linux 产物

**Files:**
- Modify: `script/prepare-release-assets.py`
- Test: `script/tests/test_updates.py`

**Interfaces:**
- Consumes: `script/version.py` 的 `build_number(version)`；既有 `prepare(directory, version, commit, notes, plugin_version)` 签名保持不变。
- Produces: 模块级常量 `ASSETS: list[tuple[str, str, str]]`，元素为 `(platform, architecture, kind)`，取值为 `[('darwin','arm64','dmg'), ('darwin','amd64','dmg'), ('windows','amd64','setup'), ('windows','386','setup'), ('linux','amd64','appimage'), ('linux','amd64','deb')]`；`manifest['assets']` 的每个条目含 `platform`、`architecture`、`kind`、`filename`、`url`、`sha256`、`size` 七个键。

- [ ] **Step 1: 写失败测试**

在 `script/tests/test_updates.py` 的 `Updates` 类中新增：

```python
def test_prepare_includes_linux_assets(self):
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        for suffix in ['darwin-arm64.dmg', 'darwin-amd64.dmg', 'windows-amd64-setup.exe', 'windows-386-setup.exe',
                       'linux-amd64.AppImage', 'linux-amd64.deb']:
            (directory / ('YTray-0.2.0-' + suffix)).write_bytes(('fixture ' + suffix).encode())
        commit = subprocess.check_output(['git', '-C', str(ROOT), 'rev-parse', 'HEAD'], text=True).strip()
        module('prepare-release-assets.py').prepare(directory, '0.2.0', commit, 'notes', '0.2.4')
        manifest = json.loads((directory / 'manifest.json').read_text())
        assets = {a['kind']: a for a in manifest['assets'] if a['platform'] == 'linux'}
        self.assertEqual(assets['appimage']['filename'], 'YTray-0.2.0-linux-amd64.AppImage')
        self.assertEqual(assets['deb']['filename'], 'YTray-0.2.0-linux-amd64.deb')
        self.assertEqual(assets['appimage']['architecture'], 'amd64')
        for kind, suffix in [('appimage', 'linux-amd64.AppImage'), ('deb', 'linux-amd64.deb')]:
            payload = (directory / ('YTray-0.2.0-' + suffix)).read_bytes()
            self.assertEqual(assets[kind]['sha256'], hashlib.sha256(payload).hexdigest())
            self.assertEqual(assets[kind]['size'], len(payload))
            self.assertTrue(assets[kind]['url'].startswith('https://aliyun-oss.yaklang.com/ytray/0.2.0/'))
        self.assertEqual(len(manifest['assets']), 6)
```

同时把既有 `test_four_platform_feeds_and_tamper_rejection` 里的 `payloads` 列表补上 `'linux-amd64.AppImage'`、`'linux-amd64.deb'` 两项，并把 `self.assertEqual(len(manifest['assets']), 4)` 改为 `6`。

- [ ] **Step 2: 运行测试确认失败**

Run: `python3 -m unittest script.tests.test_updates.Updates.test_prepare_includes_linux_assets -v`
Expected: FAIL — 抛 `ValueError: Missing payload: YTray-0.2.0-linux-amd64.AppImage`（当前脚本只收集 4 个资产）。

- [ ] **Step 3: 实现**

改 `script/prepare-release-assets.py`：

- 把硬编码的 4 元组循环换成模块级 `ASSETS`（取值见 Interfaces）。
- 文件名规则改为按 `kind` 分派，且**必须保留既有 Windows 命名**：
  `dmg → YTray-{version}-{platform}-{architecture}.dmg`、
  `setup → YTray-{version}-{platform}-{architecture}-setup.exe`、
  `appimage → YTray-{version}-{platform}-{architecture}.AppImage`、
  `deb → YTray-{version}-{platform}-{architecture}.deb`。
- `url` 仍为 `https://aliyun-oss.yaklang.com/ytray/{version}/{filename}`，`sha256`/`size` 仍取自载荷实际字节；`.sha256.txt` 旁车文件与 `SHA256SUMS` 汇总行对 Linux 资产同样生成。
- 版本号合法性沿用 `script/prepare-release-index.sh` 的正则 `^[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z][0-9A-Za-z.-]*)?$`，在 `prepare()` 开头校验，不通过抛 `ValueError`（防路径穿越）。

- [ ] **Step 4: 运行测试确认通过**

Run: `python3 -m unittest discover -s script/tests -v`
Expected: PASS（全部用例通过，含 `test_four_platform_feeds_and_tamper_rejection` 的 appcast 断言）。

- [ ] **Step 5: 提交**

```bash
git add script/prepare-release-assets.py script/tests/test_updates.py
git commit -m "feat(release): collect linux appimage and deb payloads"
```

---

### Task 2: 索引脚本接受 Linux 资产

**Files:**
- Modify: `script/prepare-release-index.sh:17-31`
- Modify: `script/test-release-index.sh`

**Interfaces:**
- Consumes: Task 1 产出的 `manifest.json`（`assets` 含 `platform=linux` 条目）。
- Produces: `release-index/latest.json`、`release-index/releases.json`、`latest.txt`、`latest-version.txt`；校验规则从"资产集合恰为 4 项"改为"必须包含 5 项 + 白名单校验"。

- [ ] **Step 1: 写失败测试**

在 `script/test-release-index.sh` 追加一段（沿用文件里既有的 `jq -n` 构造 manifest 的写法）：构造一个含 6 个资产的 manifest，其中包含 `{platform:"linux",architecture:"amd64",kind:"appimage",...}` 与 `{platform:"linux",architecture:"amd64",kind:"deb",...}`，然后

```bash
EXISTING_RELEASES_FILE="$WORK/existing.json" \
  bash "$ROOT/script/prepare-release-index.sh" "$VERSION" "$WORK/manifest.json" "$WORK/linux-out"
jq -e '.latest == "0.1.0"' "$WORK/linux-out/latest.json" >/dev/null
jq -e '[.assets[] | select(.platform=="linux")] | length == 2' "$WORK/linux-out/latest.json" >/dev/null
```

- [ ] **Step 2: 运行测试确认失败**

Run: `bash script/test-release-index.sh`
Expected: FAIL — 脚本以 `ERROR: manifest schema validation failed` 退出（非零）。

- [ ] **Step 3: 实现**

改 `script/prepare-release-index.sh` 里的 jq 校验（当前硬编码 `.assets | type == "array" and length == 4` 与精确集合比较），改为：

- `platform` 白名单：`darwin | windows | linux`。
- `kind` 白名单：`dmg | setup | appimage | deb`。
- `architecture` 白名单保持 `arm64 | amd64 | 386`；linux 只能配 `amd64`（由下面的必备集合保证）。
- 必须存在的五项集合（用 `index`/`sort` 后的数组比较）：`darwin:amd64:dmg`、`darwin:arm64:dmg`、`windows:386:setup`、`windows:amd64:setup`、`linux:amd64:appimage`。
- 去掉"总数必须为 4"的硬性断言，改为"资产总数 ≥ 5"；其余条目只要 platform/architecture/kind 在白名单内即放行（为将来的 `linux:amd64:deb`、其他架构留口子）。
- `filename` 不得含 `/` 或 `\`、`url` 必须以 `${base}` 开头、`sha256` 匹配 `^[a-f0-9]{64}$`、`size > 0` 的既有校验全部保留。
- 索引拼接、不可变槽位与降级拒绝逻辑一行不动。

- [ ] **Step 4: 运行测试确认通过**

Run: `bash script/test-release-index.sh`
Expected: PASS，输出 `release index test passed`，且既有降级拒绝、重复发布幂等等用例仍然通过。

- [ ] **Step 5: 提交**

```bash
git add script/prepare-release-index.sh script/test-release-index.sh
git commit -m "feat(release): allow linux assets in the release index"
```

---

### Task 3: 为 Linux 资产生成 Ed25519 签名

**Files:**
- Modify: `script/sign-appcasts.py:34-62`
- Test: `script/tests/test_updates.py`

**Interfaces:**
- Consumes: Task 1 的 `manifest.json`；CI secret `YTRAY_UPDATE_PRIVATE_KEY`；仓库公钥 `resources/updates/ed25519-public-key.txt`。
- Produces: `manifest.json` 中 `kind in {appimage, deb}` 的资产条目新增 `signature` 字段（base64 编码的 Ed25519 签名，对签名对象为 payload 原始字节）；macOS/Windows 的 `appcast-macos-<arch>.xml` 与 `appcast-windows-<arch>.xml` 内容与文件名不变。

- [ ] **Step 1: 写失败测试**

在 `script/tests/test_updates.py` 新增：

```python
def test_linux_assets_are_signed_in_manifest(self):
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        key = directory / 'private.pem'
        subprocess.run(['openssl', 'genpkey', '-algorithm', 'ED25519', '-out', str(key)], check=True)
        public = base64.b64encode(subprocess.check_output(['openssl', 'pkey', '-in', str(key), '-pubout', '-outform', 'DER'])[12:]).decode()
        for suffix in ['darwin-arm64.dmg', 'darwin-amd64.dmg', 'windows-amd64-setup.exe', 'windows-386-setup.exe',
                       'linux-amd64.AppImage', 'linux-amd64.deb']:
            (directory / ('YTray-0.2.0-' + suffix)).write_bytes(('fixture ' + suffix).encode())
        commit = subprocess.check_output(['git', '-C', str(ROOT), 'rev-parse', 'HEAD'], text=True).strip()
        module('prepare-release-assets.py').prepare(directory, '0.2.0', commit, 'notes', '0.2.4')
        signer = module('sign-appcasts.py')
        signer.generate(directory, key.read_text(), public)
        manifest = json.loads((directory / 'manifest.json').read_text())
        linux = {a['kind']: a for a in manifest['assets'] if a['platform'] == 'linux'}
        for kind in ['appimage', 'deb']:
            signature = base64.b64decode(linux[kind]['signature'])
            self.assertEqual(len(signature), 64)
            payload = directory / linux[kind]['filename']
            sigfile = directory / 'sig.bin'
            sigfile.write_bytes(signature)
            subprocess.run(['openssl', 'pkeyutl', '-verify', '-pubin', '-inkey', str(directory / 'public.pem'),
                            '-rawin', '-in', str(payload), '-sigfile', str(sigfile)], check=True,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.assertEqual(sorted(p.name for p in directory.glob('appcast-*.xml')),
                         ['appcast-macos-amd64.xml', 'appcast-macos-arm64.xml',
                          'appcast-windows-386.xml', 'appcast-windows-amd64.xml'])
```

测试里需要的 `public.pem` 由被测代码写出（见 Step 3），或在测试中自行用 `openssl pkey -in key -pubout` 生成。

- [ ] **Step 2: 运行测试确认失败**

Run: `python3 -m unittest script.tests.test_updates.Updates.test_linux_assets_are_signed_in_manifest -v`
Expected: FAIL — `KeyError: 'signature'`（当前脚本只产出 macOS/Windows appcast，不写 `signature`）。

- [ ] **Step 3: 实现**

改 `script/sign-appcasts.py`：

- 现有 `for platform, arch, kind in [...4 元组...]` 循环保留（继续生成 4 个 appcast XML，XML 内容与字段逐字不变）。
- 循环结束后新增 Linux 分支：对 `manifest['assets']` 中 `platform == 'linux'` 且 `kind in {'appimage','deb'}` 的资产，复用同一段 openssl 流程（`pkeyutl -sign -rawin` + 立即 `pkeyutl -verify` 自检），把 base64 签名写进该资产的 `signature` 键，再把改写后的 `manifest.json` 写回 `directory / 'manifest.json'`（保持 `indent=2`、`ensure_ascii=False`、结尾换行，与 `prepare-release-assets.py` 的写法一致）。
- 签名前的自检（公钥与私钥匹配、payload 的 sha256/size 与 manifest 一致）必须对 Linux 资产同样生效：公钥比对失败抛 `ValueError('CI update signing key does not match the embedded public key')`，载荷被篡改抛 `ValueError('Release payload mismatch before signing')`。
- 供客户端使用的公钥仍是仓库文件 `resources/updates/ed25519-public-key.txt`；本脚本不新增密钥文件。

- [ ] **Step 4: 运行测试确认通过**

Run: `python3 -m unittest discover -s script/tests -v`
Expected: PASS（含新增用例与既有 tamper rejection 用例）。

- [ ] **Step 5: 提交**

```bash
git add script/sign-appcasts.py script/tests/test_updates.py
git commit -m "feat(release): sign linux payloads with ed25519"
```

---

### Task 4: Linux 持续集成与发布 job

**Files:**
- Modify: `.github/workflows/linux.yml`（Plan A Task 1 已创建，本任务补前端构建与打包步骤）
- Modify: `.github/workflows/release.yml`

**Interfaces:**
- Consumes: Plan A 产出的 `linux/src-tauri`（Tauri 应用，`cargo test -p ytray-core` 可在无 GUI 依赖的 runner 上跑通）；Task 1–3 的脚本改动。
- Produces: `.github/workflows/linux.yml` 扩展为跑 Rust 测试 + 前端构建 + AppImage/deb 打包并上传 artifact；`release.yml` 中的 `linux` job，产出 `dist/YTray-<version>-linux-amd64.AppImage` 与 `dist/YTray-<version>-linux-amd64.deb` 两个 artifact。

> 说明：Plan A 的目录结构是 `linux/src-tauri`（Tauri 壳）+ `linux/src`（React）+ `linux/core`（Rust 核心 crate），不是 `linux/app`；打包命令在 `linux/` 目录下执行（`npm run tauri build -- --bundles appimage,deb`）。

- [ ] **Step 1: 写持续集成工作流**

在 Plan A 已建的 `.github/workflows/linux.yml` 上补齐构建步骤（该文件已含 checkout、Rust 工具链、system deps、`cargo test -p ytray-core`）：

- 增加 Node 22（`actions/setup-node@v4`）与 `npm ci --prefix linux`（`linux/` 用 npm，与 `site/` 一致）。
- 增加 `npm run build --prefix linux`（前端构建）。
- 增加 `npm run tauri build --prefix linux -- --bundles appimage,deb`（产出 AppImage 与 deb）。
- 增加 `actions/upload-artifact@v4` 上传 `linux/src-tauri/target/release/bundle/appimage/*.AppImage` 与 `linux/src-tauri/target/release/bundle/deb/*.deb`，artifact 名 `linux-amd64`（与 release job 的下载名一致）。

- [ ] **Step 2: 加发布 job**

在 `.github/workflows/release.yml` 中，于 `macos` / `windows` job 之后新增 `linux` job：

- `runs-on: ubuntu-24.04`，`needs: version`。
- 下载 `version` job 产出的 browser-extension artifact（与 macos/windows job 相同的下载方式），用 `PLUGIN_VERSION` 放进前端构建。
- 构建出 `dist/YTray-<version>-linux-amd64.AppImage` 与 `dist/YTray-<version>-linux-amd64.deb`，文件名必须与 Task 1 的规则逐字一致。
- `actions/upload-artifact@v4` 上传，artifact 名 `linux-amd64`（供 `prepare` / `publish` job 下载）。
- `prepare` job 的 `actions/download-artifact@v4` 要把 `linux-amd64` 一并下载到 `dist`（其余步骤顺序不变：`prepare-release-assets.py dist` → `sign-appcasts.py dist` → `prepare-release-index.sh`）。

- [ ] **Step 3: 验证脚本层不回归**

Run: `python3 -m unittest discover -s script/tests -v` 与 `bash script/test-release-index.sh`
Expected: 全部通过（本任务只加 CI，不改脚本）。

- [ ] **Step 4: 提交**

```bash
git add .github/workflows/linux.yml .github/workflows/release.yml
git commit -m "ci: build linux appimage and deb in release pipeline"
```

- [ ] **Step 5: 推送后核对**

推送该提交，确认 `.github/workflows/linux.yml` 与 `release.yml` 在 GitHub 上解析通过、`linux` job 的 Rust 测试与前端构建步骤为绿色。构建依赖装不上（缺 `webkit2gtk-4.1-dev`）时 job 会明确失败——这是必须修的环境问题，不要通过降级依赖绕过。

---

### Task 5: CDN 校验覆盖 Linux 资产

**Files:**
- Modify: `script/verify-release-cdn.sh`
- Modify: `script/test-release-index.sh`（如需补充用例）

**Interfaces:**
- Consumes: 已发布到 OSS 的 `latest.json` / `releases.json` 与 Linux 资产文件。
- Produces: 校验脚本对 `platform=linux` 的资产同样核对存在性、大小与 SHA-256。

- [ ] **Step 1: 写失败测试**

在 `script/test-release-index.sh` 追加：构造含 linux 资产的 `latest.json` 与 `releases.json`，用本地 `file://` 不行（脚本走 HTTP），因此改为**参数化断言**：脚本必须接受 `EXPECTED_PLATFORMS` 环境变量（默认 `darwin windows`），当设为 `darwin windows linux` 时才会校验 linux 资产；未设置时行为与现在完全一致。测试断言 `EXPECTED_PLATFORMS=darwin` 的情况下 linux 资产缺失不报错、`EXPECTED_PLATFORMS=darwin,windows,linux` 时 linux 资产缺失会报错。

- [ ] **Step 2: 运行测试确认失败**

Run: `bash script/test-release-index.sh`
Expected: FAIL（脚本尚不认识 `EXPECTED_PLATFORMS`）。

- [ ] **Step 3: 实现**

改 `script/verify-release-cdn.sh`：

- 读取 `EXPECTED_PLATFORMS`（默认 `darwin windows`），对每个平台检查 `latest.json` 中存在该平台的资产，逐个核对 `url` 可下载、`size` 与实际字节数一致、`sha256` 与实际内容一致；缺资产时报错并列出缺失项。
- 现有 darwin/windows 的检查逻辑与报错文案保持不变，只把平台列表参数化。

- [ ] **Step 4: 运行测试确认通过**

Run: `bash script/test-release-index.sh`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add script/verify-release-cdn.sh script/test-release-index.sh
git commit -m "test(release): verify linux assets against the CDN"
```

---

### Task 6: 文档与官网下载表补 Linux

**Files:**
- Modify: `README.md`（"## 下载与平台支持" 表格）
- Modify: `site/src/components/site/downloads.tsx`、`site/src/lib/site.ts`（平台与产物数据）
- Modify: `linux/README.md`（Plan A Task 16 已创建，本任务在其上补"下载与安装"一节；不要新建覆盖）
- Modify: `CHANGELOG.md`

**Interfaces:**
- Consumes: Task 1 确定的产物文件名规则。
- Produces: README 与官网下载表中出现 Linux 行：`Ubuntu 24.04+ / Debian 12+ / Fedora 41+`，`x86_64`，`YTray-<version>-linux-amd64.AppImage`（主）与 `YTray-<version>-linux-amd64.deb`（辅）。

- [ ] **Step 1: 写失败检查**

在 `script/test-release-index.sh` 追加一条一致性断言：读取 `README.md`，断言其中出现 `linux-amd64.AppImage` 与 `linux-amd64.deb` 两个产物名。当前 README 无 Linux 行 → 断言失败。

- [ ] **Step 2: 运行测试确认失败**

Run: `bash script/test-release-index.sh`
Expected: FAIL（README 缺少 Linux 产物名）。

- [ ] **Step 3: 实现**

- `README.md`：在下载表格追加两行（AppImage 与 deb），并在表下补一句基线说明："Linux 版要求 Ubuntu 24.04+/Debian 12+/Fedora 41+（需要 webkit2gtk-4.1；Ubuntu 22.04 不支持），仅提供 x86_64；GNOME 桌面需安装 AppIndicator 扩展才能显示托盘图标。"
- `site/src/components/site/downloads.tsx` 与 `site/src/lib/site.ts`：按现有数据结构追加 Linux 平台项（沿用既有条目字段，不新造结构）。
- 扩写 `linux/README.md` 的下载章节：安装（AppImage 赋可执行权限 / deb 安装）、系统依赖、托盘说明、开机自启位置、MCP 端点（`http://127.0.0.1:19222/mcp`、`http://127.0.0.1:51373/mcp`）、从源码构建（`cargo test -p ytray-core --manifest-path linux/Cargo.toml`、`npm run tauri build --prefix linux`）、已知限制（无原生电脑控制、仅 x86_64、Ubuntu 22.04 不支持、deb 安装不提供应用内更新）。
- `CHANGELOG.md`：在 Unreleased 段写 Linux 版首版支持范围与不支持项。

- [ ] **Step 4: 运行测试确认通过**

Run: `bash script/test-release-index.sh` 与 `python3 -m unittest discover -s script/tests -v`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add README.md site/src/components/site/downloads.tsx site/src/lib/site.ts linux/README.md CHANGELOG.md script/test-release-index.sh
git commit -m "docs: document linux downloads and platform requirements"
```

---

## 控制器修订附录（2026-12-12，执行阶段）

执行时以 `.superpowers/sdd/2026-12-11-linux-release-pipeline/task-N-brief.md` 为准；本附录记录与原文的差异。

### 全局

- **Linux 资产只有 amd64**：镜像站（`https://aliyun-oss.yaklang.com/browsers/chrome/manifest.json`）
  只提供 `os:"linux", arch:"x64"` 条目 → `linux:arm64` 一律不存在。
  因此 Task 2 的校验放宽成"必须包含 `linux:amd64:appimage`"、Task 3 只签 amd64 的两个资产。
- **`EXPECTED_PLATFORMS` 的语义**（Task 5）：默认 `darwin windows` → 期望 4 个资产（**与改动前完全一致**）；
  带 `linux` → 期望 6 个；平台集合必须**精确相等**（漏 linux、多出未知平台都要红）。
  `script/verify-release-cdn.sh:82` 原本硬编码 `.assets | length == 4`，这是 Task 5 必须改的那一处。

### Task 1

- 资产名：`.AppImage`（**大写 A**）与 `.deb`；`platform/architecture/kind` 三元组为
  `linux:amd64:appimage`、`linux:amd64:deb`。
- 追加要求：版本号正则校验（与 `script/prepare-release-index.sh` 的 `VERSION_RE` **逐字一致**），
  防版本号里的 `../` 造成路径穿越。

### Task 2

- 追加要求：**`linux` 平台的架构只允许 `amd64`**（`all(.assets[]; .platform != "linux" or .architecture == "amd64")`）。
- 索引拼接、不可变槽位、降级拒绝、幂等重发的逻辑**一行不动**。

### Task 3

- 签名对象是**payload 的原始字节**（与客户端 `linux/core/src/update.rs` 的 `verify_asset_signature` 同语义），
  公钥用仓库的 `resources/updates/ed25519-public-key.txt`（core 用 `include_str!` 嵌同一把）。
- 签名写回 `manifest.json` 的 `signature` 键，写回格式必须与 `prepare-release-assets.py` 一致
  （`json.dumps(manifest, indent=2, ensure_ascii=False) + '\n'`）。
- macOS/Windows 的 4 个 appcast XML **文件名与内容逐字不变**。

### Task 4

- **必须把 `prepare` job 的 `needs` 从 `[version, macos, windows]` 改成 `[version, macos, windows, linux]`**，
  否则 `prepare` 阶段 `script/prepare-release-assets.py` 会 `raise ValueError('Missing payload: ...')`。
- `.github/workflows/linux.yml` **由阶段一 Task 15e 负责**（本任务只读、不许碰）。
- `release.yml` 的 `linux` job 用 `runs-on: ubuntu-24.04`（Tauri 2 需要 `webkit2gtk-4.1`）。

### Task 5

- 脚本对外的**命令行契约不变**（仍是 `<version> <dist-dir> <index-dir>`）；
  为了能单测，把清单校验抽成可单独调用的函数。

### Task 6

- `CHANGELOG.md` 追加的位置是 **`## 0.3.6` 段**（当前未发布版本，顶部那个没有日期的段落），
  **不新建版本号**。
- `site/src/components/site/downloads.tsx`：manifest 里 linux 有 appimage 与 deb 两个资产但
  `platform:architecture` 相同 → 资产 URL 选取改为**按 `kind` 确定性选**：
  linux 的 `linux:amd64` **优先取 `kind === "appimage"`** 的资产，没有 appimage 时才退回其它 kind
  （**不依赖 manifest 里的排列顺序**；不改变 macOS/Windows 行为，它们每个 key 只有一个资产）。
- `productPlatformFor()` 对 Linux 返回 `null`（产品页只有 macos/windows 两种形态）。
- npm 的 `--prefix` 两种位置都可用：`npm --prefix linux run tauri build` 与
  `npm run tauri build --prefix linux` 等价（npm 11.x 实测：`npm run <script> --prefix <dir>`
  同样把 prefix 解析为全局配置）。
  **更正**：本附录初版曾判定"原文的 `npm run tauri build --prefix linux` 是错的"，该判定不成立。

### 最终整体审查的收口裁定（2026-12-12）

阶段二整体验收（0 Critical / 2 Major / 4 Minor）后，控制器裁定如下（**实现落在 `eb00dff`**）：

- **Major 1（CI 死动作）**：`release.yml` 的 `linux` job 原本下载 `bundled-browser-extension` artifact 却从未使用
  （Linux 前端/壳/`tauri.conf.json` 搜 `bundled-extension|yakit-browser-agent` 零命中）。
  **裁定：删掉那一步**，并**不**去实现"Linux 内置插件"（新功能，不在本次范围）；
  同时在 `linux/README.md` §9 新增第 23 条如实披露：
  **Linux 安装包不内置 Yakit Browser Agent**（macOS/Windows 的安装包内置），
  Linux 上插件由用户自行安装并经 Yak 引擎扩展通道 `ws://127.0.0.1:64333/extension` 工作，
  实例可挂载解包扩展目录（core 已支持）。
- **Major 2（CHANGELOG 误导）**：`## 0.3.6` 段的"安装包内置 Yakit Browser Agent 0.2.26"限定为
  **"Windows 与 macOS"**；不新建版本号、不动其它版本段落。
- **Minor（官网选资产）**：见上 Task 6，改为按 `kind` 确定性选 AppImage。
- **Minor（官网按钮）**：无 Linux 资产时文案补时间口径 → "Linux 版即将推出（0.3.6 起提供）"。
- **明确不做**：`script/verify-release-cdn.sh` 不复核 `signature`（职责是 CDN 完整性，签名由客户端 core 验签，属既定分工）。

**已被真实环境证明**（2026-12-12，PR `sorchk/ytray#1`，分支 `feature/linux-desktop`）：
`.github/workflows/linux.yml` **首次真实执行即全绿**（ubuntu-24.04，5m15s）——core 测试、桌面壳 `cargo check`、前端构建、
桌面壳构建与测试、`clippy`、`rustfmt` 全部通过；`package` job 产出**真实产物**：
`YTray-0.3.6-linux-amd64.AppImage`（85 MB，ELF）与 `YTray-0.3.6-linux-amd64.deb`（7 MB，
`Architecture: amd64`，`Depends: libayatana-appindicator3-1, libwebkit2gtk-4.1-0, libgtk-3-0`）。
Windows 工作流同时通过；macOS 工作流随后通过。

**仍未被证明**（发布前必须在真实环境补做）：`release.yml` 的 `linux` job **仍未真实执行**（需打 tag 或手动触发，
会真的往 OSS/CDN 发布）｜真实 `ossutil` 上传与 immutable 冲突检测｜**真实签名私钥与仓库公钥是否配对**（仓库只有公钥）｜
真实 CDN 是否接受 6 资产的 `latest.json`（线上仍是 0.3.5 / 4 资产）｜AppImage/deb 在**真实桌面会话**里能否启动
（本机是 aarch64，无法执行 amd64 产物）｜Linux 应用内更新链路走不通（core 已实现校验/验签/下载/原子替换，
**应用侧尚未接线**）。
