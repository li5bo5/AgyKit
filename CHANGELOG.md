# AgyKit 更新日志

## v1.7.0 (2026-12-21) — 适配 Antigravity v2.42.0 双槽凭据隔离 · 切号核验自锁修复 · 客户端权威额度覆盖

自 `v1.6.0` 以来的全部核心适配、缺陷修复与全仓残留清理记录如下：

### 一、全面适配 Antigravity `v2.41.3+` / `v2.42.0` 双槽凭据与严格单槽隔离
- **完整接管 Legacy / Unified 双槽与开关文件**：扩展 `ClientAuthSnapshot` 与桌面凭据管理器，同时支持 Windows Credential Manager `gemini:antigravity` / `gemini:antigravity-unified`、对应桌面回退文件（`jetski-standalone-oauth-token` / `-unified`）、CLI 凭据文件及 `~/.gemini/antigravity-unified-session` 0 字节开关文件；关闭 Unified 时先删开关再清槽，启用 Unified 时先写槽再原子创建开关。
- **对称单激活槽恢复与禁止跨槽回退**：恢复 Unified 账号时自动清理磁盘残留 Legacy 槽，恢复 Legacy 账号时自动清理 Unified 槽与开关，严禁新旧不同 OAuth Client 槽位跨槽混拷或跨槽回退读取；未带开关的孤儿 Unified 凭据不再误判为有效登录态。
- **全三端跨号净化与纯 Unified 空库清场**：快照捕获、热号回存（合并后净化）与本地导入自动按 `id_token_email` 与当前激活槽剥离异号桌面凭据槽、陈旧 `state.vscdb` 与 `app_storage.json` 缓存；无 `state.vscdb` 认证字节的纯 Unified 新账号切号时仅清空上一账号残留认证三键，不再错误回退将 Unified Token 注入旧库槽。

### 二、切号核验 14s 自锁修复与 `v2.42.0` `hasValidAuth` 适配
- **消除 `ANTIGRAVITY_SWITCH_GATE` 核验自锁**：切号拉起客户端后由健康核验直接通过 `probe_and_sync_switched_account` 只读探测本机 `language_server`，不再苦等因互斥锁阻塞的后台胶囊轮询，切号核验耗时显著缩短；切号结束后先释放互斥锁再唤醒后台胶囊。
- **适配 `v2.42.0` `GetAuthStatus` 协议变更**：`has_explicit_unauth_flag` 兼容 `{"authResult": {"hasValidAuth": true/false}}`（含 proto3 省略 `false` 场景），准确识别未认证或待验证状态。

### 三、客户端实时额度权威覆盖与全仓旧版身份回退升级
- **切号后与强刷时客户端权威覆盖软件额度**：新增 `QuotaApplyMode::AuthoritativeClientOverwrite`，在切号核验、切号后首轮同步与手动强刷时跳过旧软件百分比单调压低与 `pending_recheck` 暂缓，立即以客户端实时额度覆盖软件记录（同时保留 `is_gcp_tos` / `project_id` 非桶元数据及冷号 2 步提前重置联动基准）。
- **全仓本地身份回退升级为激活桌面槽优先**：新增 `db::read_current_local_identity_email()`（激活桌面槽 `id_token_email` -> `state.vscdb` -> `app_storage.json`），统一替换 `antigravity_capsule` LS 无邮箱回退、`token_usage` 活跃邮箱探测、切号 14s 兜底及原生登录邮箱读取中的旧版 `state.vscdb` 优先逻辑。

---

## v1.6.0 (2026-12-16) — 配额同步串行防竞态 · 周限额下限精准归类 · 双组监控归零语义对齐

自 `v1.5.0` 以来的全部核心修复与改进记录如下：

### 一、周限额最后 5 小时实时下限归类修复
- **结合汇总桶 `resetTime` 精准归类**：`extract_live_user_tier_info_at` 不再仅依赖 `5h 5min` 静态时长阈值区分周限额与 `5h` 实时下限，而是与当轮 `RetrieveUserQuotaSummary` 中 `weekly` / `5h` 桶的真实 `resetTime`（`120s` 容差）比对；彻底修复周周期最后 `5h 5min` 内将周余量瓶颈误压到 `5h` 桶（并丢失周限额滞后下压能力）的问题。

### 二、手动强刷串行化去竞态与异常退避加固
- **引入 `QUOTA_SYNC_LOCK` 串行本机配额同步**：统一协调后台轮询（`try_lock` 不阻塞顶栏悬浮窗刷新）、手动强刷（直连拉取并复用统一对齐落盘与自动切号判定，移除旧 `5s` 空等循环与死分支）以及切前刷盘（`3s` 等锁超时保护不拖慢切号），根除手动强刷与后台在途普通轮询竞态覆盖及被 `12s` 退避锁误拦截问题。
- **修复汇总接口单独异常时高频轮询**：当 `GetAuthStatus` 正常而 `RetrieveUserQuotaSummary` 异常或返回空分桶时，正确触发 `12s` 退避（同时保留已核验邮箱写入，不影响切号后启动健康检查），避免退化为 `1.2s` 无退避轮询。

### 三、Free 满额空闲退避、别名兼容与双组监控对齐
- **`Free` 账号满额 `20s` 空闲退避**：无 `gemini_5h` 桶的 `Free` 账号在 `gemini_weekly` 满额 `100%` 且当前对话无新写入时自动退避至 `20s` 轮询，产生消耗（`< 100%`）后恢复 `3s` 轮询。
- **提前重置检测别名兼容**：`detect_early_reset_buckets` 同步兼容 `"gemini-weekly"` 与 `"gemini:weekly"`，与冷号联动及全仓配额解析保持一致。
- **「双组监控」（`both`）自动切号语义对齐**：双组账号（`Pro`/`Ultra`）须 Gemini 与 Claude 均归零才触发自动切号；无 Claude 桶的单组账号（`Edu`/`Free`）在 Gemini 归零即视作全部耗尽触发切号，顶栏倒计时准确显示 `Gemini 耗尽` 且候选选号仍优先切往双组均可用账号。

---

## v1.5.0 (2026-12-16) — 切前 5h 额度精准同步 · 用量统计清空 · 依赖瘦身与全仓代码简化

自 `v1.4.0` 以来的全部核心升级、缺陷修复与架构精简记录如下：

### 一、切前 `5h` 额度精准同步与耗尽模型下压修复
- **切号前跟随「额度强刷」开关同步**：切换账号关端前，若设置页开启了「额度强刷」（`quota_refresh_minutes > 0`），自动以 `3s` 短超时先向本机 `language_server` 发起 `RetrieveUserQuotaSummary({"forceRefresh": true})` 并在完成后再读取 `GetUserStatus` 等本地状态，彻底消除强刷并发读到旧缓存导致切出冷号残留非零余量（如 `5%`）的问题（超时或失败自动降级读缓存不拖慢切号）；当「额度强刷」设为「关闭」时保持 0 额外云端请求。
- **修复耗尽禁用模型被跳过问题**：`extract_live_user_tier_info_at` 精确区分「套餐锁定禁用（`Paid Pro` / `allowedTiers`）」与「因额度耗尽置灰（`disabled: true` 且携带未过期 `resetTime`）」，放行耗尽模型参与 `0%` 实时下压，同时为 `3p` 桶补齐 `GPT` 模型标签归组。

### 二、用量统计一键清空与本地日志零拷贝脱敏
- **用量统计新增「清空」**：支持二次确认一键重置本地 Token 用量账本并保留当前会话游标，防止旧对话被重复补算；补充基础模型展示名规范化与宽窄布局控件复用。
- **零拷贝日志脱敏与配置加固**：移除 `regex` 依赖，以纯字节扫描实现邮箱与 Telegram Bot Token 零拷贝日志脱敏，降低常驻内存与运行时开销。

### 三、大幅依赖瘦身与全仓代码架构简化
- **移除 8 个冗余第三方依赖**：精简 `Cargo.toml` 移除 `png`、`open`、`dirs`、`url`、`regex`、`rand`、`fs2`、`junction` 并裁剪 `reqwest` / `tokio` / `chrono` / `sysinfo` / `tracing-subscriber` 非必要特性；移除历史 `.antigravity_cockpit` 后台建链线程（保留零依赖只读兼容）。
- **核心链路去重与性能提升**：
  - 移除 `save_account` 冗余二次 AES-256-GCM 解密合并层，直接原子加密落盘；
  - 统一三端黑盒快照构建、本地邮箱提取与「本机导入 / 原生登录」收尾落库，切号写凭据复用外层备份消除重复系统凭据读取；
  - 新增零 `HashMap` 分配的单遍容错 Protobuf 解码器（`step_type = 15`）并归口 `.gemini/antigravity` 路径与 WAL 指纹至 [antigravity_paths.rs](src/modules/antigravity_paths.rs)；
  - 移除平行忙碌标志 `NATIVE_LOGIN_CAPTURE_ACTIVE`，进程探测复用单次缓存快照，关闭「跟随启动」时冷启动少拉起 1 个 `powershell.exe`；
  - 抽取 Win32 32 位顶向下 `TopDownDibSection` RAII 守卫替换 3 处裸 GDI 句柄样板；
  - 账号卡片拖拽收拢为单轨索引并补齐越界校验，`AccountRowData` 重构为动态行切片消除 4 份重复槽位绑定；清理废弃 `session_id`、旧窗高 `620 -> 520` 强制重置及历史非汇总单模型校准兼容代码。
- **文档与指令说明同步**：补齐 README Telegram `/refresh`、`/enable_all` 指令及 `/logs` 30 条精简日志说明。

---

## v1.4.0 (2026-12-11) — 原生真透明低内存顶栏浮窗 · 10 秒可取消自动切号 · 体验与架构精简

自 `v1.3.0` 以来的全部核心升级与修复记录如下：

### 一、纯 Win32 真透明原生顶栏悬浮窗（彻底告别标题栏残影与外框色差）
- **脱离 Slint 窗口壳，原生重塑**：彻底移除 `ui/floating_bar.slint` 及其双常驻 Slint/winit 窗口对象，改用纯 Win32 `WS_POPUP | WS_EX_LAYERED` + `UpdateLayeredWindow` + CPU SDF 抗锯齿圆角与 GDI 灰阶文字合成实现（[native_floating_bar.rs](src/platform/native_floating_bar.rs)），零新增第三方依赖、零 GPU/显存常驻，进一步降低主窗口关闭后的后台常驻内存。
- **常态 100% 真透明融入**：常态下胶囊外围间隙全透明穿透，胶囊热区采用肉眼零色差隐形命中机制（`alpha = 1`），无需再填涂实色矩形背景；物理根除 Windows 经典标题栏（`AgyKit-v1.3.x` + `[x]`）与局部重绘残留问题。
- **独立柔影气泡与极简交互**：悬停胶囊浮现平滑半透明圆角底与带柔和外投影的原生中文提示气泡；取消单击防误触，改为**双击任意胶囊**唤醒 AgyKit 主控制面板。

### 二、新版单行顶栏精准避让与当前对话指标锁准
- **单行顶栏动态锚定**：重构 [floating_bar.rs](src/platform/floating_bar.rs) 像素条带扫描逻辑，统一识别单栏右侧与分栏/右侧辅助侧栏中部 `⋮` 集群的左边界及垂直中心线，动态避让 `Update` 按钮与分栏拖动，窄空间支持 `0..=3` 四级自适应收敛，并在被更高 Z 序实窗口遮挡时自动隐藏防穿模。
- **固定 4 项极简指标**：精简顶栏为 `[压缩次数]`、`[上下文%]`、`[缓存到期倒计时]`、`[当前对话实时速率]` 4 项纯当前对话指标（缓存倒计时最后 1 分钟自动亮起琥珀色胶囊背景提醒）。
- **对话锁定与速率防串台修复**：适配 Antigravity 整串 25 UTF-16 窗口标题截断规则与 WSL 标记；切换至空白新对话页立即归零；对话空闲或新一轮任务未产生首个模型输出前，实时速率强制归零防旧值串台。

### 三、自动切号 10 秒倒计时提醒 & 60 秒连续切号冷却
- **可取消 10 秒倒计时胶囊**：触发余额归零自动切号时，顶栏浮窗原地切换为醒目琥珀色 **10 秒倒计时提示胶囊 +「取消」按钮**（即便平时关闭了悬浮窗开关，倒计时期间也会临时显现提示并于结束后自动隐藏）；点击「取消」立即中止并进入 60 秒冷却。
- **60 秒防连续切号保护**：切号服务（[service/mod.rs](src/service/mod.rs)）新增 60 秒全局冷却期拦截，防止主界面、Telegram 与自动切号在短时间内重复连续触发切号。

### 四、接口精简、界面细节与死代码清理
- **移除本地 `/acc` Hook 链路**：删除 `src/modules/agy_command.rs` 与设置页「切号命令」开关（启动期保留静默清理老版本遗留 `hooks.json` / `agykit-hook.cmd` 的升级自愈逻辑）；账号按序号/关键词查找能力收拢至 [account.rs](src/modules/account.rs) 供 Telegram 远程控制面直接复用。
- **主窗口与设置弹窗优化**：移除主窗口内部与 Win11 DWM 重复的 `8px` 自绘圆角及整窗裁剪（保留 `1px` 直角细框兜底），解决虚拟机 / Win10 未开启硬件圆角裁剪时四角露白穿帮问题；优化设置弹窗滚动区边距与自适应高度。
- **全仓死代码清理**：清理 `theme.slint` 废弃主题令牌、`controller.rs` 只写不读字段及多处历史冗余派生与不可达日志分支。

---

## v1.3.0 (2026-12-08) — 本地 Token 用量统计 · 主界面轻量化重构

- **本地 Token 用量统计**：新增纯本地只读 SQLite 增量统计引擎与主窗口「用量统计」标签页（支持今日 / 近 7 天 / 近 30 天 / 累计切换、按账号最近使用顺序排列与可折叠基础模型明细）。
- **主界面轻量化重构**：标题栏三段式几何居中布局、全宽横向配额进度条、1px 主窗口外边框、原位身份标签下拉框，以及账号卡片常规光标与超 4px 拖拽切换抓手。
- **周限额重置防误报**：早重置检测限定为周限额桶（原值 ≤ 97% 且跳变至 100%，或单次突增 > 5%，连续两次轮询确认）。
- **精简与清理**：移除设置页备份与恢复备份功能及 `rfd` 等冗余代码与依赖。
