# Core v2 第二阶段：Rust 核心

分支 `v2-phase2`（基于 v2-phase1，main 发布线不动，开源发布暂停）。

## 架构

```
React+TS 界面 ──localhost HTTP──> Python 服务（模型/MCP/记忆/语音/工具桥）
     │ 审批轮询/决定经 Tauri command 直连
     ▼
Rust 核心（src-tauri/src/core/）
  rules.rs     规则表（硬拦截/敏感路径/聊天档工具表）
  policy.rs    路径归一、受保护写、敏感读、命令触碰、SSRF、脱敏
  gate.rs      权限三档（Rust 直读 config permission_mode）+ 审批注册表
  scheduler.rs 聊天/语音 job 并发槽（2 并发、排队、租约回收）
  watchdog.rs  服务崩溃/假死判定与退避状态机
  audit.rs     审计 JSONL（5MB×5 轮转、脱敏、src=rust-core）
  server.rs    门控 HTTP 服务（127.0.0.1 随机端口 + 令牌）
```

- Python 执行类操作（run_command/write_file/mcp_call）先经 Rust
  `/decide` 决策：硬检 → 档位 → 审批阻塞等待；Python policy 第二道。
- 读文件/列目录/搜索/联网先经 Rust 硬检；聊天档工具门在 Rust。
- 审批注册表在 Rust：前端经 Tauri command 轮询 pending 并决定，
  超时 300 秒自动拒绝，绝不默认放行。
- 聊天/语音 job 先向 Rust 调度器申请槽位，跑完释放。
- 审计统一由 Rust 写同一文件 `~/.wbagent/audit.log`；
  Python audit 转发 Rust，不可达回退本地写。
- 看门狗线程盯 Python 服务子进程 + 心跳文件
  （`service_heartbeat.json`，2 秒一写）：崩溃/假死自动拉起，
  60 秒内 3 次退避 5 分钟，用户主动退出不拉起。
  不用 v1 的 user_exit.flag（停 v1 时会误挡，已真机踩坑修复）。
- 门控未注入（v1/开发/测试）时 Python 回退原逻辑；
  已注入但门控不可达时拒绝执行，绝不静默放行。
- `CORE_GATE_INFO_FILE` 显式设置时才写门控端口/令牌文件（真机验证用）。

## Codex 分工

电脑 Codex（桌面包内 CLI 0.177.4）做机械代码：规则表移植 +
153 条安全测试向量。审查：向量用 Python 原规则逐条复核，
6 条差异均为部署路径/DNS 口径（Rust 侧已覆盖旧版路径）；
向量纳入 Rust 测试 `codex_test_vectors`（151 条实际断言，
2 条公网 URL uncertain 跳过）。

## 测试（真机 Windows 11，2026-12-15）

- Rust：`cargo test --lib` 18/18 PASS（含 153 向量、审批超时/批准、
  full 档硬拦截、chat 档工具门、调度排队/租约、看门狗退避、审计脱敏）
- Python：39/39 PASS（原 37 不回归 + Rust 门控客户端 2 项）
- 前端：tsc + vite build 通过；cargo build 通过

## 真机验证

停 v1 → 起 v2（tauri dev）→ 验 → 停 v2 → WMI 恢复 v1（心跳新鲜）。

- 硬拦截实测全拒：改注册表、关机、写系统目录、写 v2 源码、
  写 v1 源码、读 .ssh、私网 URL；正常命令放行。档位 approve
  由 Rust 读配置确认。
- 审批模拟：pending 注册 → 面板弹窗截图 → 批准 → allowed。
  （初版 HTTP 轮询被 CORS 拦，改 Tauri command 直连后弹窗正常。）
- 调度：acquire/release/stats 正常。
- 审计：Rust 决策落 audit.log，src=rust-core。
- 语音：Ctrl+Alt+V 进出圆形窗截图（只验窗口/桥接，未耗模型额度）。
- 看门狗：杀 Python 服务后约 2 秒拉起新进程，心跳 pid 更新。
- 退出：停 v2 后无服务残留，gate_info 验证文件已删，v1 恢复运行。

截图：`~/workspace/butler_build/v2_phase2/shots/`（panel/approval）。

## 未达/待验

- 设置窗第二阶段未单独截图（第一阶段已验，设置逻辑未改）。
- 审批弹窗真人点击手感、拖拽/毛玻璃手感待用户确认。
- NSIS 打包、开机自启迁 Rust 未做（第三阶段执行层收口时处理）。
- 语音全流程（麦克风/打断）未测，省额度。
- 仍是应用层策略非 OS 隔离：full 档蓄意混淆命令可能绕文本识别，
  与 P0 审计结论一致，未做独立账户/VM。
