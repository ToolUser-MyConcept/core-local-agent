# Core — Local Agent

[中文](README.md)

A resident local agent for Windows: dark-acrylic desktop panel with an
energy-orb animation, voice-call mode, screen takeover (Computer Use),
and tool/MCP execution. It is a local executor, not a cloud chatbot;
its territory is this PC.

## Features

- **Panel**: summon with a hotkey (default Win+`); chat, history,
  settings. Interface language 中文 / English switchable in Settings
  (default Chinese, applies immediately).
- **Voice call**: Ctrl+Alt+V opens a circular voice window; offline SenseVoice
  recognition + Silero VAD, neural TTS with local Matcha fallback,
  barge-in supported. Exit with Ctrl+Alt+V / Win+` or the
  hover-revealed X.
- **Screen takeover**: Gemini Computer Use screenshot understanding plus
  mouse/keyboard control, blue breathing halo; grabbing mouse/keyboard
  pauses (green) and resumes after 5s idle, while using them again or
  for over 2s during the pause exits takeover and asks whether to
  continue. Esc emergency-stops.
- **Two permission axes**: "what it may touch" (read-only / workspace /
  unrestricted) x "when to ask" (always / only out of bounds / never),
  plus an approval cache (deletes, screenshots and takeover are never
  cached). Hard blocks (registry, system settings, shutdown, its own
  source and config, ...) always apply. Transactional multi-file
  patches roll back as a whole on failure.
- **Memory candidates**: the model and auto-distillation only write
  candidates for your review; nothing enters long-term memory unconfirmed.
- **MCP**: pinned versions with a hash manifest; listing tools never
  launches a process.
- **Reliability**: watchdog auto-restart, start on boot, request-budget
  circuit breaker, audit log.

## Install (Windows)

The app is a single `core.exe` (Tauri + React + Rust, no Python runtime)
and needs the WebView2 Runtime (bundled with Windows 11). Use a Release
build, or build from source (Rust + Node): `scripts\build_v2.ps1`.

```powershell
powershell -ExecutionPolicy Bypass -File install.ps1
```

The installer downloads the voice models (~400 MB, once; skip if you do
not need voice — chat still works), pre-installs the pinned MCP servers
(Node + Python 3.14; only the fetch/time/search MCP servers themselves
are Python packages), and writes a sample config to
`%USERPROFILE%\.wbagent\`.

## Bring your own API key

On first launch open Settings (gear) and paste your own key in the
API key card. The provider (Gemini / Anthropic / OpenAI / DeepSeek /
Zhipu, ...) is auto-detected; the key is saved and the app restarts only
after verification. Keys live only in `%USERPROFILE%\.wbagent\config.json`
on your PC. Screen takeover needs a Gemini key; chat, voice and web
search work with other providers.

## Layout

- `src-tauri/src/core/` Rust core: brain (model/tools/memory/MCP),
  execution engine, permission gate, voice, takeover, activity hook;
  tests via `cargo test`
- `frontend/` React UI; `frontend/orb-src/` energy-orb animation source
- `Core/soul/` persona templates (SOUL.md / IDENTITY.md — make them yours)
- `Core/记忆/` long-term memory (created at runtime, never committed)
- `scripts/` build/dev/model-download/MCP-install PowerShell scripts
- `tools/mcp/manifest.json` pinned MCP manifest (binaries not committed;
  paths use the `${CORE_HOME}` placeholder, expanded at launch)
- Not committed: `models/`, config and keys, logs, WebView2 profile data

## Security notes

- Ask-always by default; its own source/config/audit/soul/memory are
  model-unwritable (path-level policy, not keyword matching)
- Sensitive files refused, web_fetch blocks loopback/private networks,
  screenshots need confirmation
- Hard input limits enforced in the execution layer
- This is application-layer policy, not OS isolation: enable "never ask"
  only in scenarios you trust

## Supply-chain verification

[![CI](https://github.com/ToolUser-MyConcept/core-local-agent/actions/workflows/ci.yml/badge.svg)](https://github.com/ToolUser-MyConcept/core-local-agent/actions/workflows/ci.yml)

- **Voice models**: every file in `scripts/download_models.ps1` is
  pinned to a SHA256 (sources and dates in the script header).
  Downloads are verified before extraction/placement, existing files
  are verified too, and a mismatch deletes the file and stops.
- **MCP**: lockfiles are committed
  (`tools/mcp/filesystem/package-lock.json`,
  `tools/mcp/python/uv.lock` plus a fully pinned, hashed
  `requirements.txt`). Installs run only `npm ci` and
  `pip install --require-hashes`; the `manifest.json` hashes are the
  repo-pinned trust anchor, verified file by file before and after
  install. The script never recomputes hashes to certify itself.
- **Rust / frontend**: `src-tauri/Cargo.lock` and
  `frontend/package-lock.json` are committed. CI (Windows, on
  push/PR) runs `npm ci`, the frontend build, and
  `cargo test --locked`, with actions pinned to commit SHAs; lockfile
  drift fails the build.

## License

Non-commercial open source: no commercial promotion, no charges.
Project code under CC BY-NC 4.0 (see `LICENSE`, finalized by the author).
Third-party components and model sources/licenses are
listed in `ATTRIBUTION.md`.
