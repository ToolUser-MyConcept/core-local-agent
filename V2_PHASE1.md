# Core v2 第一阶段：Tauri + React 壳，Python 退为后台服务

分支 `v2-phase1`（main 发布线不动，开源发布暂停）。

## 架构

```
React+TS 界面 (frontend/)
  面板聊天 / 设置 / 语音圆形窗 / 审批弹窗 / 能量球动效(iframe)
        │  localhost HTTP，随机端口 + 每次启动令牌 (X-Core-Token)
Python 服务 (code/agent/service.py，仅标准库)
  聊天 job / 事件轮询 / 审批阻塞等待 / 设置白名单 / API key 更换
  语音桥 / 待审核记忆 / 隐私
        │  直接复用，不重写
现有逻辑：Brain(agent.py) / tools / executor / policy / MCP /
          candidates / voicemode / apiswitch / budget / session
Tauri Rust 壳 (src-tauri/)
  三窗口(面板/设置/语音) / Windows acrylic 毛玻璃 / 全局快捷键
  Python 服务拉起与退出清理 / 面板右下角停靠 / 关窗只收起
```

接口选 localhost HTTP 而非 Tauri command 逐个转发：Python 服务可
独立启动、独立测试；审批在工作线程阻塞、事件轮询的语义天然契合；
Rust 层不复制一遍业务接口。第二阶段权限/调度迁 Rust 时接口面不变。

## 已完成

- Python 服务桥 + 6 项回归测试（全套 37/37 PASS，原 31 项不回归）
- React 界面：面板聊天（历史载入、状态行、空格进语音、Esc 收起）、
  设置（语言中英即时切换、模型、思考强度、权限三档、API key 卡
  自动识别/选服务商、待审核记忆确认/删除、隐私开关/删活动、退出）、
  审批弹窗、语音圆形窗（纯黑圆、无文字、隐形 X 靠近显示、点 X 退出）、
  能量球动效 iframe 嵌入并按状态驱动（idle/listening/thinking/speaking）
- Tauri 壳：三窗口配置、acrylic windowEffects、Ctrl+Alt+Space 唤醒
  （语音窗开着时同键退出语音）、Ctrl+Alt+V 语音进出、服务生命周期
- 前端云端构建通过（tsc 类型检查 + vite build，含动效页同步）
- 构建/开发脚本：`scripts/dev_v2.ps1`、`scripts/build_v2.ps1`

## 真机待验（云端无 Windows / 无 Rust 工具链，未验证）

1. `cargo tauri dev` 首次编译（Tauri v2 API、global-shortcut 插件、
   capabilities 权限、windowEffects acrylic 配置是否被接受）
2. 真毛玻璃效果、透明窗边缘、语音圆窗外透桌面、拖拽手感
3. 全局快捷键与 v1 旧版同时运行会抢键——真机试 v2 前先退 v1
4. Python 服务由壳拉起（pythonw 路径、就绪行、退出清理无残留进程）
5. 语音全流程（麦克风/打断/晓晓音色）、审批弹窗、接管类工具审批
6. NSIS 打包与资源路径（bundle resources 里的 Python 代码定位：
   安装版 repo_root 靠 CORE_HOME/ exe 祖先目录搜索，需真机确认）
7. 图标全套生成（build_v2.ps1 首次自动跑 tauri icon）

## 已知缺口

- 历史对话只有当前开机段（与 v1 一致）；今天/昨天/更久页签未迁
- 开机自启、看门狗仍是 v1 机制，v2 壳未接（第二阶段随核心迁 Rust）
- 活动采集（focus_hook）未由 v2 壳拉起，隐私开关只控暂停文件
- 语音电平未回传界面（动效 setAudioLevel 接口在，服务未推 level 事件）
- 设置窗尺寸固定 780×640，未做 v1 的宽增半高减半滚动布局复刻细节

## 下一阶段建议（第二阶段：Rust 核心）

权限三档/硬拦截/审批/调度/看门狗/审计迁 Rust，Python 只留模型、
MCP、记忆、语音。先真机验完第一阶段再开工，避免在未验壳上叠核心。

## 真机验证记录（2026-12-15，Windows 11）

- cargo build 通过（补 icon.ico、修 Exit MutexGuard 借用生命周期后）；
  tauri dev 三窗口运行，Python 服务由壳拉起并监听随机端口。
- 面板/设置/语音圆形窗截图验证：设置含语言中英、模型、思考强度、
  权限三档、API Key 卡；Ctrl+Alt+V 进出语音、面板自动隐藏/恢复。
- 真机修三处：界面等服务就绪取令牌、服务 CORS 放行开发期 vite 来源、
  状态自动重试；消息区 min-height 防输入框被挤出。
- 未验：语言切换点击落点（合成鼠标 DPI 偏移）、审批弹窗真机手感、
  输入框底部可见性、NSIS 打包、真毛玻璃与拖拽手感（截图为深色亚克力观感）。
- 验证后旧版 v1 已 WMI 恢复（主进程/看门狗/采集器/心跳正常）。
