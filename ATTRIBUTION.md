# 来源与许可证标注（Attribution）

本项目为个人非商业开源项目：**无商业目的推广，不收费**。
项目自身代码的许可证见 `LICENSE`（CC BY-NC 4.0，待作者最终确认）。
以下第三方组件不随本项目改变许可证，各自权利归原作者所有；
模型文件不随仓库分发，由 `scripts/download_models.py` 从官方源下载。

| 组件 | 用途 | 来源 | 原许可证 |
|---|---|---|---|
| SenseVoiceSmall（int8 ONNX） | 本机语音识别 | FunAudioLLM / 阿里巴巴，ONNX 版由 sherpa-onnx 转换 | FunASR Model Open Source License v1.1（须标注来源与作者、保留模型名 SenseVoiceSmall） |
| Matcha-TTS（zh-baker）+ Vocos | 本机语音合成回退 | Matcha-TTS / icefall，Baker 数据 | 代码 MIT；Baker 训练数据仅限非商业使用 |
| Silero VAD | 语音断句 | Silero Team | MIT |
| sherpa-onnx | 语音推理引擎 | k2-fsa | Apache-2.0 |
| edge-tts | 微软神经语音合成客户端 | rany2/edge-tts | GPL-3.0（仅作独立依赖调用，未并入本项目代码） |
| CustomTkinter | 设置界面 | Tom Schimansky | MIT |
| Pillow | 图像处理 | Pillow contributors | HPND（MIT 风格） |
| NumPy | 音频数值 | NumPy developers | BSD-3-Clause |
| sounddevice / PortAudio | 录音播放 | spatialaudio / PortAudio | MIT |
| Three.js | 动效页 3D（vendor/three.min.js，文件头含许可证） | Three.js Authors | MIT |
| Tailwind CSS | 动效页样式（vendor/tailwindcss.js） | Tailwind Labs | MIT |
| Microsoft.Web.WebView2 | 动效宿主（编译时从 NuGet 下载） | Microsoft | Microsoft 软件许可条款（随 SDK） |
| MCP 服务器（filesystem/fetch/time/duckduckgo） | 工具扩展（清单见 tools/mcp/manifest.json，本体不入库） | Model Context Protocol / 各作者 | MIT / Apache-2.0（以各包为准） |

兼容性说明：CC BY-NC 4.0 只覆盖本项目自身代码；上表组件中
MIT/Apache/BSD 允许再分发与标注，NC 限制不会取消它们原有的权利，
但使用者须同时遵守各组件许可证。edge-tts 为 GPL-3.0，本项目仅以
独立 Python 包形式调用、不复制其代码；如介意可删去该依赖，
语音合成自动回退本机 Matcha。Matcha 的 Baker 数据本身限非商业，
与本项目非商业定位一致。
