# Core — Local Agent

[中文](README.md)

A resident local agent for Windows: dark-acrylic desktop panel with an
energy-orb animation, voice-call mode, screen takeover (Computer Use),
and tool/MCP execution. It is a local executor, not a cloud chatbot;
its territory is this PC.

## Features

- **Panel**: summon with a hotkey (default Ctrl+Alt+Space); chat, history,
  settings. Interface language 中文 / English switchable in Settings
  (default Chinese, applies immediately).
- **Voice call**: Space opens a circular voice window; offline SenseVoice
  recognition + Silero VAD, neural TTS with local Matcha fallback,
  barge-in supported. Exit with Ctrl+Alt+V / Ctrl+Alt+Space or the
  hover-revealed X.
- **Screen takeover**: Gemini Computer Use screenshot understanding plus
  mouse/keyboard control, blue breathing halo, pauses when you grab the
  mouse, Esc emergency-stops.
- **Three permission modes**: Full access / Ask first (default) / Chat only.
  Hard blocks (registry, system settings, shutdown, its own source and
  config, ...) apply in every mode.
- **Memory candidates**: the model and auto-distillation only write
  candidates for your review; nothing enters long-term memory unconfirmed.
- **MCP**: pinned versions with a hash manifest; listing tools never
  launches a process.
- **Reliability**: watchdog auto-restart, start on boot, request-budget
  circuit breaker, audit log.

## Install (Windows)

Requires Python 3.11+ and the WebView2 Runtime (bundled with Windows 11).

```powershell
powershell -ExecutionPolicy Bypass -File install.ps1
python code\agent\agent.py
```

The installer installs dependencies, builds the animation host `host.exe`
from source, and downloads the voice models (~400 MB, once; skip it if
you do not need voice — chat still works).

## Bring your own API key

On first launch open Settings (gear) and paste your own key in the
API key card. The provider (Gemini / Anthropic / OpenAI / DeepSeek /
Zhipu, ...) is auto-detected; the key is saved and the app restarts only
after verification. Keys live only in `%USERPROFILE%\.wbagent\config.json`
on your PC. Screen takeover needs a Gemini key; chat, voice and web
search work with other providers.

## Layout

- `code/agent/` main program (agent/ui/tools/executor/policy/computer/llm/i18n)
- `code/agent/assets/live2d/host/` animation host source `host.cs` + `build.ps1`
- `code/perception/` activity collection (focus_hook / context_reader)
- `Core/soul/` persona templates (SOUL.md / IDENTITY.md — make them yours)
- `Core/记忆/` long-term memory (created at runtime, never committed)
- `tests/` regression suite: `python tests/run_tests.py`
- `tools/mcp/manifest.json` pinned MCP manifest (binaries not committed)
- Not committed: `models/`, config and keys, logs, WebView2 profile data

## Security notes

- Ask-first by default; its own source/config/audit/soul/memory are
  model-unwritable (path-level policy, not keyword matching)
- Sensitive files refused, web_fetch blocks loopback/private networks,
  screenshots need confirmation
- Hard input limits enforced in the execution layer
- This is application-layer policy, not OS isolation: enable Full access
  only in scenarios you trust

## License

Non-commercial open source: no commercial promotion, no charges.
Project code under CC BY-NC 4.0 (see `LICENSE`, pending author's final
confirmation). Third-party components and model sources/licenses are
listed in `ATTRIBUTION.md`.
