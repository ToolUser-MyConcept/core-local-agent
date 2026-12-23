# Core — Local Agent（主机智能体）

[English](README.en.md)

常驻本机的 Windows 本地智能体：深色亚克力桌面面板 + 能量球动效 +
语音通话 + 看屏接管（Computer Use）+ 工具/MCP 执行。
定位是本地执行体，不是云端聊天机器人；领地就是这台电脑。

## 功能

- **面板**：热键唤醒（默认 Win+`），对话、历史、设置；
  界面语言中文 / English 可在设置里切换（默认中文，即时生效）。
- **语音通话**：Ctrl+Alt+V 进入圆形语音窗，本机 SenseVoice 离线识别 +
  Silero VAD 断句，微软神经语音合成（断网回退本机 Matcha），
  说话可打断；Ctrl+Alt+V / Win+` 或悬停 X 退出。部分转写提前开工：
  说话间隙 350ms 起增量转写，本地启发式判断请求完整即派发，
  不等断句（借鉴 Freefall 常规路；Live 常连因免费额度不做）。
- **看屏接管**：Gemini Computer Use 截图理解 + 鼠标键盘操作，
  蓝色呼吸光晕提示，你一动鼠标/键盘即绿灯暂停，停满 5 秒自动继续；
  绿灯时再动、或持续用超过 2 秒即退出接管并问你是否继续，Esc 急停。
  动作后 settle 等屏幕静止再截图，变化帧检测（没变化发小图省额度），
  前台窗口 UIA 元素编号清单随截图给模型优先按编号中心点击；
  config `computer_mode` 可选 drive（默认）/dry-run（只演练）/
  guide（只指不点）/background（编号优先）。
- **执行与权限两轴**：「能碰什么」（只读 / 工作区内 / 不限范围）×
  「何时问我」（每次问 / 越界才问 / 不问），另有批准缓存（同类不再问，
  删除/截图/接管永不缓存）；硬拦截分两层：危险删除/关机/注册表与
  Core 自身配置目录永不放行，其余敏感路径可在设置「放行名单」填
  具体路径，命中改弹审批（不缓存），未命中仍硬拒。事务补丁多文件
  改动失败整包回滚。
- **记忆候选制**：模型与自动提炼只能写待审核候选，你确认才进正式记忆。
- **MCP**：预装固定版本 + 哈希清单，列工具不启动程序。
- **可靠性**：看门狗崩溃自拉起、开机自启、请求预算熔断、审计日志。

## 安装（Windows）

程序本体是单个 `core.exe`（Tauri + React + Rust，无 Python 运行时），
需要 WebView2 Runtime（Win11 自带）。用 Release 包，或从源码构建
（需 Rust + Node）：`scripts\build_v2.ps1`。

```powershell
powershell -ExecutionPolicy Bypass -File install.ps1
```

安装脚本下载语音模型（约 400MB，只需一次；不需要语音可跳过，
聊天不受影响）、预装固定版本 MCP server（需 Node + Python 3.14，
仅 MCP 的 fetch/time/search 三个 server 本身是 Python 包）、
在 `%USERPROFILE%\.wbagent\` 生成示例配置。

## 填你自己的 API key

首次启动打开设置（齿轮），在 API key 卡片粘贴你自己的 key：
自动识别服务商（Gemini / Anthropic / OpenAI / DeepSeek / 智谱等），
验证通过才保存并自动重启。key 只存在本机 `%USERPROFILE%\.wbagent\config.json`，
不上传任何地方。看屏接管需要 Gemini key；换其他模型聊天/语音/搜索不受影响。

## 目录

- `src-tauri/src/core/` Rust 核心：脑子（模型/工具/记忆/MCP）、
  执行引擎、权限门控、语音、接管、活动采集；单测 `cargo test`
- `frontend/` React 界面；`frontend/orb-src/` 能量球动效源文件
- `Core/soul/` 人格设定模板（SOUL.md / IDENTITY.md，改成你自己的）
- `Core/记忆/` 长期记忆（运行时生成，不入库）
- `scripts/` 构建/开发/模型下载/MCP 预装脚本（PowerShell）
- `tools/mcp/manifest.json` MCP 固定版本清单（工具本体不入库，
  路径用 `${CORE_HOME}` 占位，启动时展开为程序根目录）
- 不入库：`models/` 语音模型、配置与密钥、日志、WebView2 运行时档案

## 安全要点

- 默认每次问；自身源码/配置/审计/soul/正式记忆模型不可写（路径级策略）
- 敏感文件拒绝读取，web_fetch 禁本机/内网，截图需确认
- 输入硬上限在执行层写死，模型参数调不高
- 命令与 MCP 子进程绑 Windows Job Object，超时/结束整棵进程树终止，后代不脱离存活
- API key 以 DPAPI（当前 Windows 用户）加密存 config.json（`api_key_dpapi`），旧明文首次启动自动迁移清除
- 这是应用层策略，不是系统隔离：「不问」请只在你信任的场景开启

## 供应链校验

[![CI](https://github.com/ToolUser-MyConcept/core-local-agent/actions/workflows/ci.yml/badge.svg)](https://github.com/ToolUser-MyConcept/core-local-agent/actions/workflows/ci.yml)

- **语音模型**：`scripts/download_models.ps1` 里每个文件钉死 SHA256
  （来源与日期写在脚本头），下载后先校验再解压/落位，已存在的文件
  也校验，失败删除并报错。
- **MCP**：锁文件入库（`tools/mcp/filesystem/package-lock.json`、
  `tools/mcp/python/uv.lock` + 全量钉版带哈希的 `requirements.txt`），
  安装只走 `npm ci` 与 `pip install --require-hashes`；
  `manifest.json` 哈希是仓库钉死的信任锚，装前装后逐文件校验，
  不符报错停，脚本不会重算哈希自动认证。
- **Rust / 前端**：`src-tauri/Cargo.lock` 与
  `frontend/package-lock.json` 入库；CI（Windows，push/PR 触发）
  跑 `npm ci` + 前端构建 + `cargo test --locked`，actions 钉死
  commit SHA，锁文件漂移即失败。

## 许可证

非商业开源，无商业目的推广、不收费。自身代码 CC BY-NC 4.0
（见 `LICENSE`，作者已定稿）；第三方组件与模型来源、
原许可证见 `ATTRIBUTION.md`。
