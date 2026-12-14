# Core — Local Agent（主机智能体）

[English](README.en.md)

常驻本机的 Windows 本地智能体：深色亚克力桌面面板 + 能量球动效 +
语音通话 + 看屏接管（Computer Use）+ 工具/MCP 执行。
定位是本地执行体，不是云端聊天机器人；领地就是这台电脑。

## 功能

- **面板**：热键唤醒（默认 Ctrl+Alt+Space），对话、历史、设置；
  界面语言中文 / English 可在设置里切换（默认中文，即时生效）。
- **语音通话**：空格进入圆形语音窗，本机 SenseVoice 离线识别 +
  Silero VAD 断句，微软神经语音合成（断网回退本机 Matcha），
  说话可打断；Ctrl+Alt+V / Ctrl+Alt+空格或悬停 X 退出。
- **看屏接管**：Gemini Computer Use 截图理解 + 鼠标键盘操作，
  蓝色呼吸光晕提示，你一动鼠标即暂停，Esc 急停。
- **执行与权限三档**：完全权限 / 需审批（默认）/ 仅聊天；
  硬拦截（注册表、系统设置、关机、自身源码与配置等）任何档位生效。
- **记忆候选制**：模型与自动提炼只能写待审核候选，你确认才进正式记忆。
- **MCP**：预装固定版本 + 哈希清单，列工具不启动程序。
- **可靠性**：看门狗崩溃自拉起、开机自启、请求预算熔断、审计日志。

## 安装（Windows）

需要 Python 3.11+ 与 WebView2 Runtime（Win11 自带）。

```powershell
powershell -ExecutionPolicy Bypass -File install.ps1
python code\agent\agent.py
```

安装脚本会装依赖、从源码编译动效宿主 `host.exe`、下载语音模型
（约 400MB，只需一次；不需要语音可跳过下载，聊天功能不受影响）。

## 填你自己的 API key

首次启动打开设置（齿轮），在 API key 卡片粘贴你自己的 key：
自动识别服务商（Gemini / Anthropic / OpenAI / DeepSeek / 智谱等），
验证通过才保存并自动重启。key 只存在本机 `%USERPROFILE%\.wbagent\config.json`，
不上传任何地方。看屏接管需要 Gemini key；换其他模型聊天/语音/搜索不受影响。

## 目录

- `code/agent/` 主程序（agent/ui/tools/executor/policy/computer/llm/i18n 等）
- `code/agent/assets/live2d/host/` 动效宿主源码 `host.cs` + `build.ps1`
- `code/perception/` 活动采集（focus_hook / context_reader）
- `Core/soul/` 人格设定模板（SOUL.md / IDENTITY.md，改成你自己的）
- `Core/记忆/` 长期记忆（运行时生成，不入库）
- `tests/` 回归测试套件：`python tests/run_tests.py`
- `tools/mcp/manifest.json` MCP 固定版本清单（工具本体不入库）
- 不入库：`models/` 语音模型、配置与密钥、日志、WebView2 运行时档案

## 安全要点

- 默认需审批档；自身源码/配置/审计/soul/正式记忆模型不可写（路径级策略）
- 敏感文件拒绝读取，web_fetch 禁本机/内网，截图需确认
- 输入硬上限在执行层写死，模型参数调不高
- 这是应用层策略，不是系统隔离：完全权限档请只在你信任的场景开启

## 许可证

非商业开源，无商业目的推广、不收费。自身代码 CC BY-NC 4.0
（见 `LICENSE`，发布前待作者最终确认）；第三方组件与模型来源、
原许可证见 `ATTRIBUTION.md`。
