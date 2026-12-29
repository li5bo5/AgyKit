# AgyKit

[![Platform](https://img.shields.io/badge/Platform-Windows-0078D6?logo=windows&logoColor=white)](https://github.com/li5bo5/AgyKit/releases)
[![Built with Rust](https://img.shields.io/badge/Rust-Slint_Native-orange?logo=rust)](https://www.rust-lang.org/)
[![Release](https://img.shields.io/github/v/release/li5bo5/AgyKit?label=Release&color=1a73e8)](https://github.com/li5bo5/AgyKit/releases/latest)
[![License: AGPL v3](https://img.shields.io/badge/License-AGPL_v3-blue.svg)](LICENSE)

**AgyKit** 是一款基于 **纯 Rust + Slint** 构建的 Windows 原生桌面端 **Antigravity 多账号管理、纯本地状态快照切号、纯 Win32 顶栏真透明跟随悬浮窗、本地 Token 用量统计与 Telegram 远程控制助手**。单文件便携运行，纯软件渲染极低内存与 CPU 占用。

> **核心原则**：**0 Google 云端直连请求 · 0 CDP 调试端口注入 · 0 官方页面劫持 · 不动官方任何按钮**。

---

## 为什么选择 AgyKit？

| 维度 | AgyKit 的设计实现 |
| --- | --- |
| **零风控边界** | 本软件自身不向 Google OAuth / CloudCode 发送任何云端请求，无后台冷号轮询；登录与 Token 续期完全由原版官方 Antigravity 客户端自然完成。 |
| **零劫持纯净** | 不附加 `--remote-debugging-port`、不修改 `app.asar`、不劫持 `fetch`、不向官方页面注入脚本，完整保留官方升级与更新按钮原样。 |
| **切号不断链** | 关端自动回存原活跃号最新本地快照，三端原子替换 + 失败全量回滚 + 全局防重入锁 + 60s 防抖冷却 + 10~20s 启动身份健康核验。 |
| **原生顶栏融入** | 纯 Win32 `WS_EX_LAYERED` 真透明分层工具窗，常态 100% 透明无外框色差，动态锚定单行顶栏 `⋮` 左侧并避让 `Update` 与分栏，遮挡与全屏态自动隐藏。 |
| **手机远程掌控** | 内置零驻留 Telegram 控制面，无需公网 IP 或中转服务器，手机随时查额度、切号、重启客户端与查看脱敏日志。 |

---

## 工作原理一览

```mermaid
flowchart LR
    subgraph Local["本机只读遥测（零 CDP · 零云端流量）"]
        LS["官方 language_server.exe<br/>daemon/hub_&lt;port&gt;.json"] -- "127.0.0.1 只读直连" --> SYNC["实时配额同步 &amp; 身份核验"]
        DB["conversation_summaries.db &amp; conversations/*.db<br/>SQLITE_OPEN_READ_ONLY"] -- "WAL 指纹缓存 · 锁定当前对话" --> BAR["顶栏 4 项真透明悬浮窗 &amp; 本地 Token 用量统计"]
    end

    subgraph Switch["纯本地黑盒状态快照切号"]
        REQ["切号入口<br/>主界面 / Telegram / 10s 倒计时自动切号"] --> LOCK["全局防重入锁 &amp; 60s 冷却<br/>关闭客户端 &amp; 回存原热号快照"]
        LOCK --> WRITE["备份现场 → 原样原子写入目标三端快照<br/>Credential + state.vscdb + app_storage"]
        WRITE -- "任一步失败" --> ROLLBACK["全量回滚原热号 &amp; 恢复现场"]
        WRITE -- "写入成功" --> LAUNCH["无参数拉起原版客户端<br/>2B + 本地身份健康核验"]
    end
```

---

## 核心特性

### 一、纯本地三端状态快照切号（0 Google 云端请求）
- **原版登录，本地留存**：账号登录与 Token 静默续期全部交由官方原版 Antigravity 客户端完成；切出当前热账号时，关端释放文件锁后自动回存其最新三端快照（保留已有有效数据库快照，若切前备份失败则通过 Telegram 发送提醒并照常继续切号）。
- **三端原子写入与失败回滚**：切号前尝试备份 **Windows Credential Manager + 桌面/CLI 凭据文件**、`state.vscdb`（认证三键原始字节 + Onboarding 同一 SQLite `IMMEDIATE` 事务）与 `app_storage.json`（引导校验键）；写入失败时按已捕获备份自动全量回滚并尝试拉起客户端恢复现场。
- **防重入、60 秒全局冷却与启动健康核验**：主界面、Telegram 远程、余额归零自动切号与客户端登录共享同一全局互斥锁，并内置 **60 秒连续切号全局冷却保护**；切号拉起客户端后自动执行 10~20 秒进程存活与身份一致性核验。
- **10 秒可取消自动切号与熔断**：支持 `关闭 / Gemini / Claude / 双组监控` 四档策略；触发余额归零自动切号时，顶栏浮窗先原地切换为醒目琥珀色 **10 秒倒计时提示胶囊 +「取消」按钮**（即便平时关闭了悬浮窗开关，倒计时期间也会临时显现提示并于结束后自动隐藏，点击「取消」立即中止并进入 60 秒冷却）；严格按主面板卡片顺位（从左到右、从上到下，卡片左上角标有 `#1`、`#2`…）自当前账号向后环形查找首个目标组可用的已启用账号（双组监控下优先双组齐全），内置 **60 秒冷却**与 **连续 2 次失败熔断**。
- **冷账号零流量时间投影**：休眠冷账号绝不后台扫号，仅按官方预计重置时间在本地实时投影倒计时，跨过重置点自动标为「已重置」。
- **静态密文加密与自愈**：单账号详情（含三端快照）与 Telegram Bot Token 均采用随机 12 字节 Nonce 的 **AES-256-GCM** 加密落盘；为支持整目录拷贝与跨电脑迁移，本地主密钥文件（`secure-account-storage.key`）存放于同一数据目录（用于防单文件裸露外泄，请妥善保管整个数据目录，切勿外传）；配置与索引全走 `atomic_write`，支持基于 SHA-256 校验的 `.bak` 损坏自愈与读取失败熔断保护。

---

### 二、零 CDP 注入与纯 Win32 顶栏 4 项真透明悬浮窗
- **彻底零调试参数**：始终以原版纯净方式启动客户端，并在启动时自动清理桌面、开始菜单与任务栏快捷方式中历史残留的 `--remote-debugging-*` 参数。
- **2B 本机回环只读同步 & 当前对话精准锁定**：精准匹配存活的官方 `language_server.exe` PID 读取 `%USERPROFILE%\.gemini\antigravity\daemon\hub_<port>.json`，仅通过 `127.0.0.1` 只读调用本机服务同步配额与实时登录身份；同时以 `SQLITE_OPEN_READ_ONLY` + `.db-wal` 指纹缓存读取 `conversation_summaries.db`（适配窗口标题截断与分栏锁定当前顶层对话，过滤后台并行任务与子代理防乱跳）与 `conversations/<id>.db`，绝不阻塞宿主写入。
- **纯 Win32 真透明融入的顶栏悬浮窗**：基于 `WS_POPUP | WS_EX_LAYERED` + `UpdateLayeredWindow` 实现（零 GPU/显存常驻，常态外围间隙 100% 真透明穿透，彻底告别标题栏残影与外框色差）；动态扫描识别单栏与分栏/右侧辅助侧栏下主对话 `⋮` 的左边界及垂直中心线，自动贴靠 `⋮` 左侧 `10px` 并动态避让 `Update` 按钮（窄空间支持 `0..=3` 四级自适应逐项收敛，被更高 Z 序实窗口遮挡、最小化或 `F11` 全屏时自动隐藏，不占任务栏、不抢焦点）。固定展示当前对话 4 项指标（缓存倒计时最后 1 分钟胶囊自动亮起琥珀色背景提醒），鼠标悬停浮现半透明圆角底与柔影中文气泡提示：

| 序号 | 展示项 | 显示形式 | Hover 提示 | 交互行为 |
| --- | --- | --- | --- | --- |
| 1 | 压缩次数 | 纯数字（当前对话） | 上下文压缩 | 单击无动作 / **双击唤醒主面板** |
| 2 | 上下文占用 | 百分比（当前对话） | 上下文 | 单击无动作 / **双击唤醒主面板** |
| 3 | 缓存倒计时 | `5:00` 秒级倒计时（无缓存 `--` / 到期 `已过期` / 最后 1 分钟琥珀底提醒） | 缓存倒计时 | 单击无动作 / **双击唤醒主面板** |
| 4 | 生成速率 | 当前对话实时速率（空闲或未输出 `0 tok/s`） | 实时速率 | 单击无动作 / **双击唤醒主面板** |

---

### 三、极简桌面交互、本地 Token 用量统计与账号管理
- **轻量化账号卡片与平滑拖拽**：
  - 顶部展示邮箱、配额刷新按钮与 `归属地 ↗` 快捷核验，卡片空白区支持超 `4px` 阈值平滑拖拽排序（自动持久化顺位）；
  - 中部左侧为启用圆点开关（实心启用 / 空心停用），右侧三等分布局：**`[身份标签 ▾]`**（原位下拉框，支持核验或手动调整 `Ultra / Pro / Pixel / Edu / Free`）、**`[活跃中 / 休眠中 / 已停用]`**、**`[切换账号 / 当前账号 / 未启用]`**；
  - 下半区以全宽横向配额进度条直观展示 `Gemini` 与 `Claude and GPT` 双组 `Week / 5h` 剩余额度百分比与重置倒计时。
- **纯本地「用量统计」标签页**：
  - 主窗口顶部支持一键切换 **「账号列表 / 用量统计」**；后台以 `SQLITE_OPEN_READ_ONLY` + `.db-wal` 指纹游标只读增量统计本地 `conversations/*.db`（覆盖主对话、独立子代理与后台任务），按账号切换时间线精准归属并原子持久化至 `token_usage.json`；
  - 支持 **今日 / 近 7 天 / 近 30 天 / 累计** 四档时间范围切换，按账号最近使用顺序排列并支持展开/折叠各基础模型 Token 明细。
- **统一「账号管理」弹窗**：
  - 点击右上角 **「账号管理」** 打开：上方为高度自适应的已保存账号列表（展示邮箱、身份标签与当前标记，点「删除」行内原地切换为 `取消 / 确认删除` 防误触；切号或登录等待中自动锁定防误删）；
  - 下方并排 **「客户端登录」**（自动备份当前热号 → 暂清登录态拉起原版客户端登录 → 自动捕获快照与初始额度，中途取消或未登录关端自动全量回滚）与 **「本机导入」**（直接读取当前已登录官方客户端三端快照）；删除账号同步清理 `.json.bak` 残留。
- **贴心桌面选项**：支持日间 / 夜间 / 跟随系统显示模式、动态防失联「隐藏托盘」（仅 Antigravity 运行或切号期间隐藏，客户端退出时自动显现托盘防失联）以及跟随 Antigravity 启动。

---

### 四、零驻留 Telegram 远程控制面
- **零驻留独立控制面**：纯出站长轮询、无需公网端口；关闭开关即零协程零内存占用；启动自动排空离线期间积压旧指令防误触；支持多 `Chat ID` 白名单鉴权、网络报错剥离 URL 防 Token 入日志、纯文本安全分片与全场景切号成败回执（失败附最近 12 行脱敏日志）：

| Telegram 指令 | 作用 |
| --- | --- |
| `/acc`（兼容 `/account`） | 查看全部账号状态、标签与 `5h / Week` 剩余额度及倒计时 |
| `/acc <序号\|关键词>` | 远程纯本地快照切号并回报健康核验结果与耗时 |
| `/refresh` | 强刷当前活跃账号额度并回报账号列表 |
| `/enable_all` | 一键启用全部已停用账号 |
| `/status`（兼容 `/statue`） | 巡检 AgyKit / 本地面板 / Antigravity / 当前账号四维状态 |
| `/restart` | 持有全局互斥锁安全优雅重启原版 Antigravity 客户端 |
| `/logs` | 拉取最近 30 条已过滤轮询噪声并脱敏的精简运行日志便于远程排障 |

**Telegram 3 步快速配置**：
1. 在 Telegram 向 [@BotFather](https://t.me/BotFather) 创建机器人获取 **Bot Token**，向 [@userinfobot](https://t.me/userinfobot) 查询数字 **Chat ID**；
2. 打开你创建的机器人对话并点击 **Start / 开始** 发送任意消息激活会话；
3. 在 AgyKit 设置页开启 **Telegram**，展开填入 Bot Token 与 Chat ID（多个用英文逗号分隔），点击 **「测试推送」** 验证通过即可。

---

## 下载与使用

前往 [GitHub Releases](https://github.com/li5bo5/AgyKit/releases/latest) 下载最新单文件便携版 `AgyKit-v<版本>.exe`，双击即可直接运行，无需安装额外运行库。

### 命令行 / 自动化脚本脱离终端启动

在受 Windows 作业对象（Job Object，`KILL_ON_JOB_CLOSE`）或进程树清理机制托管的终端/自动化脚本环境中，`Start-Process`、`explorer.exe`、`cmd /c start` 拉起的子进程可能随当前命令退出而被一并回收。如需在命令行脱离当前进程树常驻启动，可通过 WMI `Win32_Process.Create` 委托系统 `wmiprvse.exe` 创建独立进程：

```powershell
Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
    CommandLine = '"C:\path\to\AgyKit-v<版本>.exe"'
}
```

> **说明**：
> - 返回 `ReturnValue = 0` 并输出 `ProcessId` 即表示创建成功（可再用 `Get-Process -Name "AgyKit*"` 核验存活）。
> - 日常桌面交互使用仍建议直接**双击 `.exe`**；经 WMI 创建的进程可能因窗口站/桌面上下文限制不主动弹出主窗口（后台配额同步、本地 Token 用量统计与 Telegram 控制面均正常运行）。

---

## 从源码构建

需要 Windows 环境与 Rust 工具链（`cargo`）：

```powershell
# 1. 零警告静态检查与全量单元测试
$env:RUSTFLAGS = "-D warnings"
cargo clippy --all-targets
cargo test

# 2. 一键构建单文件便携版（自动归档至 release-portable\AgyKit-v<版本>.exe）
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\build-portable.ps1
```

---

## 开源协议与致谢

- Author: [li5bo5](https://github.com/li5bo5)
- 本项目采用 **GNU Affero General Public License v3.0 (AGPL-3.0)** 开源协议，详见 [LICENSE](LICENSE)。
- 本项目基于 Rust 与 [Slint](https://slint.dev) 构建，第三方开源许可声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
