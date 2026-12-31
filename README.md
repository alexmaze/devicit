<p align="center">
  <img src="assets/AppIcon-1024.png" width="96" height="96" alt="Devicit App Icon" />
</p>

<h1 align="center">Devicit</h1>

<p align="center">
  <strong>原生 macOS USB 投屏与操控工具，一站式支持 Android、iOS 与 HarmonyOS NEXT</strong>
</p>

<p align="center">
  <a href="https://github.com/alexmaze/devicit/releases/latest">
    <img src="https://img.shields.io/github/v/release/alexmaze/devicit?label=Release" alt="Latest Release" />
  </a>
  <img src="https://img.shields.io/badge/macOS-13.0%2B-000000?logo=apple&logoColor=white" alt="macOS 13.0+" />
  <img src="https://img.shields.io/badge/Rust-2024%20%2B%20GPUI-DEA584?logo=rust&logoColor=white" alt="Rust + GPUI" />
  <a href="NOTICE">
    <img src="https://img.shields.io/badge/License-Apache--2.0-blue" alt="Apache-2.0 License" />
  </a>
</p>

<p align="center">
  <img src="assets/screenshot.png" width="880" alt="Devicit 同窗展示 Android、iOS 与 HarmonyOS NEXT 设备投屏" />
</p>

---

## 核心特性

- **三端原生 USB 投屏**：在同一款原生 macOS 应用中连接并操控 **Android**、**iOS（27+）** 与 **HarmonyOS NEXT** 设备。
- **多设备同窗并排分屏**：支持同时展示多台 USB 设备，窗口尺寸与画面比例自动贴合，并按设备独立记忆清晰度、点击标识、永不熄屏与物理屏状态。
- **原生低延迟硬件管线**：基于 Rust + [GPUI](https://www.gpui.rs/) 构建，结合 macOS `VideoToolbox` 进行 H.264 / HEVC 硬件解码，低延迟、低 CPU 占用。
- **内置 MP4 录屏、一键截图与点击准星**：支持原流透传录制或将自定义点击准星与按压波纹直接合成进 MP4，以及通过右侧操作栏一键截图（保存无损 PNG 至与视频相同的 `~/Movies/devicit` 目录并同步复制到系统剪贴板），完成后可一键在 Finder 中定位。
- **中文输入栏与完整键鼠映射**：支持桌面鼠标点击/拖拽/滚轮、键盘按键映射及独立中文输入抽屉。
- **自动与一键更新**：支持启动静默检查、定时检查、菜单手动检查与一键下载校验替换重启；基于原生 `NSURLSession`，自动遵循 macOS 系统代理。

## 平台能力对比

| 能力 | Android | iOS (27+) | HarmonyOS NEXT |
| --- | :---: | :---: | :---: |
| USB 有线投屏与低延迟解码 | ✅ | ✅ | ✅ |
| 鼠标点击 / 拖拽 / 滚轮 | ✅ | ✅ | ✅ |
| 侧边功能键（电源 / 音量 / 返回 / 主屏 / 多任务） | ✅ | ✅ | ✅ |
| 中文输入栏 | ✅ | ⚠️ 仅直接发送 ASCII（中文需手机端粘贴） | ✅ |
| 多档清晰度切换（流畅 / 均衡 / 原画） | ✅ | —（设备原生流） | ✅ |
| MP4 录屏（支持叠加点击准星） | ✅ | ✅ | ✅ |
| 一键截图（保存 PNG 并复制剪贴板） | ✅ | ✅ | ✅ |
| 永不熄屏 | ✅ | — | ✅ |
| 投屏时关闭物理屏幕 | ✅ | — | ❌（系统限制，息屏后无法继续投屏） |
| 无线投屏 | ✅（IP 直连 / 无线配对 / USB 切无线） | 规划中（二期） | ✅（IP 直连 / USB 切无线） |

## 系统要求与安装

### 系统要求

- **操作系统**：macOS 13.0（Ventura）及以上。
- **芯片架构**：GitHub Releases 预编译安装包为 **Apple Silicon（`arm64`）**；Intel Mac 用户可参考下方[开发者指南](#开发者指南)从源码本地构建。

### 下载与安装

1. 前往 [GitHub Releases](https://github.com/alexmaze/devicit/releases/latest) 下载最新版本：
   - `.dmg`：双击打开后将 **Devicit.app** 拖入 **Applications（应用程序）**；
   - 或 `.zip`：解压后将 **Devicit.app** 移入 **Applications**。
2. **首次打开说明（ad-hoc 签名）**：
   当前发布包使用 ad-hoc 签名，首次从浏览器下载打开时若 macOS 提示“无法验证开发者”或“应用已损坏”，请在终端执行一次以下命令清理隔离属性，随后正常打开即可：

   ```zsh
   xattr -cr /Applications/Devicit.app
   ```

## 连接准备（按平台）

连接 USB 数据线后，Devicit 会自动扫描并列出设备，点击设备卡片即可开始投屏；多台设备已连接时，可点击标题栏右侧的 `+` 号在同窗中并排添加更多设备。

### Android

1. 在手机上开启 **开发者选项 → USB 调试**，连接电脑后点击 **允许 USB 调试**。
2. 本机需安装 `adb`（Android Platform-Tools），例如通过 Homebrew 安装：
   ```zsh
   brew install --cask android-platform-tools
   ```
3. Devicit 会按以下顺序自动查找 `adb`：
   - 已记住的手动路径 → `PATH` 中的 `adb` → `$ANDROID_HOME/platform-tools/adb` → `$ANDROID_SDK_ROOT/platform-tools/adb` → `~/Library/Android/sdk/platform-tools/adb` → `/opt/homebrew/bin/adb` → `/usr/local/bin/adb`。
   - 若自动未找到，可通过顶部菜单 **devicit → 选择 adb…**（或空状态错误提示中的按钮）手动指定。
4. 应用已内置 `scrcpy-server v5.2`，无需手动向手机推送服务端。

### iOS

1. 设备系统需为 **iOS 27 及以上**。
2. 使用 USB 连接后，在 iPhone 上点击 **信任此电脑**，并开启 **设置 → 隐私与安全性 → 开发者模式**。
3. macOS 端需具备 **Xcode / iOS Developer Disk Image**（Devicit 会自动探测 `/Library/Developer/DeveloperDiskImages/iOS_DDI/Restore` 与当前 `xcode-select` 路径下的 `iOS_DDI/Restore` 并按需挂载）。

### HarmonyOS NEXT

1. 在设备上开启 **USB 调试** 并在弹窗中信任电脑。
2. 本机需安装 `hdc`（随 DevEco Studio 或 HarmonyOS Command-Line Tools 提供）。Devicit 会按以下顺序自动查找 `hdc`：
   - 已记住的手动路径 → `PATH` 中的 `hdc` → `$HARMONY_HOME` / `$OHOS_SDK_HOME` → `/Applications/DevEco-Studio.app/Contents/sdk/default/openharmony/toolchains/hdc` → `~/Library/Huawei/Sdk/openharmony/toolchains/hdc` → `/opt/homebrew/bin/hdc` → `/usr/local/bin/hdc`。
   - 若自动未找到，可通过顶部菜单 **devicit → 选择 hdc…** 手动指定。
3. 应用已内置 HOScrcpy 设备端组件，无需额外下载或部署 SDK。

## 交互、快捷键与清晰度档位

### 鼠标交互

- **左键点击 / 拖拽**：触控点击与滑动。
- **右键点击**：返回（Back）。
- **中键点击**：回到主屏幕（Home）。
- **滚轮 / 触控板滚动**：画面滚动。

### 键盘快捷键

| 快捷键 | 功能 |
| --- | --- |
| `⌘ ⇧ N` | 打开 / 收起网络设备连接面板 |
| `⌘ K` | 打开 / 收起中文输入栏 |
| `⌘ 0` | 窗口贴合当前画面比例 |
| `⌘ ⇧ R` | 开始 / 停止 MP4 录屏 |
| `⌘ ⇧ X` | 显示 / 隐藏点击准星标识 |
| `⌘ ⇧ B` | 返回 |
| `⌘ ⇧ H` | 主屏幕 |
| `⌘ ⇧ S` | 多任务切换 |
| `⌘ ⇧ P` | 电源键 |
| `⌘ ⇧ ↑` / `⌘ ⇧ ↓` | 音量加 / 音量减（侧边栏按钮支持长按连发） |
| `⌘ Q` | 退出应用 |

### 清晰度档位

设备栏右上角下拉菜单可按设备独立切换清晰度（录屏进行中会暂时锁定清晰度以避免重新协商中断录制）：

| 档位 | Android（最大边长 / 码率 / 帧率） | HarmonyOS NEXT（帧率 / 码率） |
| --- | --- | --- |
| **流畅** | `1280px` · `4 Mbps` · `30 fps` | `60 fps` · `12 Mbps` |
| **均衡**（默认） | `1920px` · `8 Mbps` · `60 fps` | `90 fps` · `20 Mbps` |
| **原画** | 设备原始分辨率 · `12 Mbps` · `60 fps` | `120 fps` · `30 Mbps` |

## 自动更新

Devicit 内置原生自动更新器，无需第三方更新框架：

- **自动检查**：默认开启，应用启动约 3 秒后静默检查一次，常驻运行时每 12 小时自动检查一次；可在菜单栏 **devicit → 自动检查更新** 中随时勾选开启或关闭。
- **手动检查**：点击菜单栏 **devicit → 检查更新…**，即时返回当前版本状态或弹出新版本面板。
- **非打扰提示**：自动检查发现新版本时，仅在标题栏右侧点亮紧凑版本徽章，不会弹窗打断投屏或录屏；点击徽章可展开更新面板查看更新日志，并选择 **一键更新并重启**、**稍后提醒** 或 **跳过此版本**。
- **安全与可靠机制**：
  - 使用 macOS 原生 `NSURLSession`，直接遵循系统网络代理（HTTP / HTTPS / SOCKS5 / PAC）与系统证书链。
  - 优先拉取 GitHub Releases 的 `latest.json`（规避 GitHub REST API 未认证限流），并自动兼容回退至 GitHub Releases API + `SHA256SUMS.txt`。
  - 下载完成后强制校验 **SHA-256 摘要**、`Info.plist` Bundle ID 与版本号，以及 `codesign --verify --deep --strict`。
  - 若当前有设备正在录屏，会自动禁止重启安装，避免损坏录像文件。
  - 重启替换脚本会先等待旧进程完全退出并释放单实例锁，随后备份旧包并原子替换、清理 `com.apple.quarantine` 后自动拉起新版；任意步骤异常（或管理员提权被取消）会自动回滚并恢复旧版。
  - 在开发模式（`cargo run`）或只读磁盘映像 / App Translocation 路径下，自动降级为提示原因并提供「打开发布页下载」入口。

## 本地数据与日志路径

| 用途 | 路径 |
| --- | --- |
| 偏好设置（窗口位置、工具路径、设备配置、更新设置） | `~/Library/Application Support/devicit/prefs.json` |
| 服务端缓存与更新暂存目录 | `~/Library/Application Support/devicit/`（更新暂存位于 `updates/`，重启后自动清理） |
| 运行日志（自动保留近 7 天） | `~/Library/Logs/devicit/devicit-YYYYMMDD.log` |
| 自动更新替换日志 | `~/Library/Logs/devicit/updater.log` |
| MP4 录屏与 PNG 截图文件 | `~/Movies/devicit/<设备名>-YYYYMMDD-HHMMSS.{mp4,png}` |

## 开发者指南

### 前置环境

- macOS 13.0+ 与 Xcode Command Line Tools
- Rust Stable 工具链（支持 Edition 2024）
- Python 3（运行版本/清单辅助脚本；若需重新生成 `assets/AppIcon.icns`，额外需要 `Pillow`）

### 源码运行与测试

```zsh
# 启动调试版
cargo run

# 运行全部 Rust 单元测试（锁定 Cargo.lock）
cargo test --locked

# 运行发布辅助脚本单元测试
python3 scripts/next-version.py --self-test
python3 scripts/generate-latest-json.py --self-test
```

### 本地打包

```zsh
# 仅构建并签名 dist/Devicit.app
./scripts/package-macos.sh

# 指定版本并生成完整发布产物（.app / .dmg / .zip / SHA256SUMS.txt）
VERSION=0.2.0 ./scripts/package-macos.sh --release-artifacts
```

### 本地测试自动更新闭环

可通过 `DEVICIT_UPDATE_URL` 环境变量将更新源指向本地 HTTP 服务，验证完整检查、下载、校验、替换与重启流程：

```zsh
VERSION=0.1.0 ./scripts/package-macos.sh
mkdir -p /tmp/devicit-e2e && ditto dist/Devicit.app /tmp/devicit-e2e/Devicit.app
VERSION=0.1.1 ./scripts/package-macos.sh --release-artifacts

python3 scripts/generate-latest-json.py \
  --version 0.1.1 --tag v0.1.1 --arch arm64 \
  --zip dist/Devicit-v0.1.1-macos-arm64.zip \
  --sha256sums dist/SHA256SUMS.txt \
  --asset-url http://127.0.0.1:18080/Devicit-v0.1.1-macos-arm64.zip \
  --notes "## What's Changed\n* feat: local auto-update verification" \
  --output dist/latest.json

python3 -m http.server 18080 --directory dist
# 另开终端启动旧版应用：
DEVICIT_UPDATE_URL=http://127.0.0.1:18080/latest.json /tmp/devicit-e2e/Devicit.app/Contents/MacOS/devicit
```

### CI 自动发布流程

仓库通过 [.github/workflows/release.yml](.github/workflows/release.yml) 实现自动化发版：

- **自动触发**：推送到 `main`（纯 Markdown 文档修改自动忽略）时，由 [scripts/next-version.py](scripts/next-version.py) 基于上一次 SemVer Tag 之后的 Conventional Commits 计算下一版本号：
  - `fix:` / 其他普通提交 → `patch` 递增；
  - `feat:` → `minor` 递增；
  - `feat!:` 或正文包含 `BREAKING CHANGE:` → `major` 递增；
  - 提交信息包含 `[skip release]` → 跳过发布。
- **手动触发**：支持通过 GitHub Actions `workflow_dispatch` 指定 `bump` 策略或显式 SemVer 版本号。
- **发布产物**：自动构建签名并上传 `.dmg`、`.zip`、`SHA256SUMS.txt` 以及供内置更新器读取的 `latest.json`。

### 项目结构

```text
devicit/
├── .github/workflows/release.yml  # macOS 自动打标与 Release 发布流水线
├── packaging/Info.plist           # macOS .app 元信息模板
├── scripts/
│   ├── package-macos.sh           # 编译、签名与 dmg/zip/SHA256SUMS 打包脚本
│   ├── next-version.py            # Conventional Commits 自动版本计算脚本
│   ├── generate-latest-json.py    # latest.json 更新清单生成脚本
│   └── make-app-icon.py           # AppIcon.icns 生成脚本
├── assets/                        # 应用图标、内置 scrcpy-server 与 HOScrcpy 组件
└── src/
    ├── main.rs                    # 入口与单实例接管
    ├── ui/                        # GPUI 窗口、分屏布局、视频画面与更新面板
    ├── session/                   # 设备发现、多设备会话管理、录屏与帧率统计
    ├── updater/                   # 版本比对、NSURLSession 网络、校验与原子自更新
    ├── adb.rs / control.rs        # Android 投屏与控制
    ├── ios.rs / ios_stream.rs     # iOS 27+ CoreDevice 投屏与 HID 控制
    ├── harmony*.rs / hdc.rs       # HarmonyOS NEXT 投屏与输入控制
    ├── decoder.rs / encoder.rs    # VideoToolbox 硬件编解码
    └── recorder.rs / overlay.rs   # MP4 录制与点击准星叠加
```

## 常见问题（FAQ）

**Q：打开 Devicit 时系统提示“无法验证开发者”或“应用已损坏”？**  
A：因为当前发布包采用 ad-hoc 签名，首次从浏览器下载会带有 macOS 隔离属性。执行 `xattr -cr /Applications/Devicit.app` 后重新打开即可。通过应用内一键更新升级时会自动清理隔离属性。

**Q：提示找不到 `adb` 或 `hdc`？**  
A：请先安装 Android Platform-Tools 或 DevEco Studio / HarmonyOS 命令行工具；若工具安装在自定义路径，可通过顶部菜单栏 **devicit → 选择 adb… / 选择 hdc…** 手动指定，应用会持久记住该路径。

**Q：如何连接无线（Wi-Fi / 局域网）设备进行投屏？**  
A：当前支持 **Android** 与 **HarmonyOS NEXT** 无线投屏（iOS 无线投屏将在下期支持）：
- 若已在终端通过 `adb connect` / `hdc tconn` 或系统无线调试连接好设备，Devicit 会自动识别并显示 `Wi-Fi` 角标，点击即可手动开始投屏（仅单台 USB 设备会自动投屏，网络设备需手动点击）。
- 也可点击标题栏右上角 Wi-Fi 图标（或按 `⌘ ⇧ N`）打开「连接网络设备」面板，直接输入 `IP:端口` 连接、使用 Android 11+ 无线配对码配对，或对已连接的 USB 设备一键开启无线通道；历史连接地址会自动记住以便后续一键重连。
- 当同一台设备同时存在 USB 与无线连接时，Devicit 会按硬件序列号自动去重并优先展示 USB 连接，拔掉数据线后无线卡片会自动出现。

**Q：检查更新失败或下载缓慢怎么办？**  
A：Devicit 使用系统原生 `NSURLSession`，会自动遵循 macOS「系统设置 → 网络」中的系统代理配置。若网络受限或需要排查详情，可查看 `~/Library/Logs/devicit/` 下的运行日志与 `updater.log`，也可在更新面板中点击「打开发布页下载」手动获取安装包。

## 开源致谢与许可证

本项目基于 **Apache-2.0** 协议开源，详细第三方声明见 [NOTICE](NOTICE)：

- [scrcpy](https://github.com/Genymobile/scrcpy)（`scrcpy-server`）— Apache License 2.0
- [idevice](https://github.com/jkcoxson/idevice) — MIT License
- [HOScrcpy](https://gitcode.com/OpenHarmonyToolkitsPlaza/HOScrcpy) — HarmonyOS NEXT 设备端投屏组件（Copyright Huawei Device Co., Ltd.）
- [GPUI](https://www.gpui.rs/) — Rust 原生 GPU 加速 UI 框架
