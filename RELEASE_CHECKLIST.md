# 发布前清单（Core 开源）

云端整理已完成，发布到 GitHub 前还需在作者电脑/账号上确认：

- [x] **许可证最终确认**：作者 2026-12-14 定稿 CC BY-NC 4.0
      （署名-非商业），LICENSE 为摘要+官方全文链接。
- [x] **云端补验证**：2026-12-14 测试 31/31 PASS、全量 py_compile
      通过、密钥/个人路径复扫干净（tests 内 `D:\wbagent` 仅为
      拦截测试样例）。
- [ ] **宿主编译验证**：在 Windows 上运行
      `code/agent/assets/live2d/host/build.ps1` 编译 host.exe，
      启动面板确认动效、拖拽、语音圆形窗正常（云端无法编译验证）。
      2026-12-14 评估：现有算力环境（InstaBox/魔搭/Kaggle/Colab/
      AI Studio）均为 Linux，无 Windows 虚拟桌面；替代为作者电脑
      恢复后真机验证，或推送后用 GitHub Actions Windows runner
      编译+跑测试（无桌面交互，语音/UI 手感仍需真机）。
- [ ] **真机冒烟**：`install.ps1` 全流程、填自己的 key、设置里切换
      中文/English、审批弹窗、语音通话各走一遍。
- [ ] **Git 历史**：作者 2026-12-14 决定保留原历史。云端副本为
      新仓库（原仓库历史未随复制带出）；待作者电脑可达后拉取原
      仓库 bundle，以原历史为基、开源整理作为后续提交合并，
      验证历史连续并做密钥扫描后再推。
- [ ] **GitHub 授权推送**：用作者账号建仓库并推送（未授权前不推）。
- [ ] 可选：仓库截图/GIF、Topics、Release 首版打包。

## 2026-12-16 更新（v2 高优先三件后）

- [x] **全历史密钥扫描**（2026-12-16）：全部 58+ 提交 patch 文本扫
      Google/OpenAI/GitHub/AWS/JWT/MuseLink token/私钥格式，0 命中；
      Bearer 命中仅代码构造与脱敏测试样例。HEAD 个人痕迹
      （姓名/邮箱/IP/Tailnet/钱包）0 行。历史可疑文件名仅
      frontend/tsconfig.json（误报）。
- **历史合并方案**：`main`（v1 开源整理，c5bd707）是
      `v2-brain-rust` 的祖先，v2 领先 58 提交、main 无独有提交。
      发布时直接 fast-forward：`git checkout main && git merge
      --ff-only v2-brain-rust`，历史连续无合并冲突。v1 原仓库历史
      已随 v1 删除（2026-12-15 用户下令），云端历史即现存完整历史，
      不再等 bundle。
- [x] **遗留 Python 清理**（2026-12-16）：仓库删旧主程序/测试/
      requirements（.py 归零，动效源迁 frontend/orb-src）；安装目录
      删 code/、验收残留与 29 个 exe 备份（留 1 个回滚）。
- [x] **安装流程**（2026-12-16）：模型下载与 MCP 预装改 PowerShell
      （scripts/download_models.ps1、install_mcp.ps1，固定版本+本机
      重算清单哈希）；install.ps1 生成示例配置；README 中英更新
      v2 口径。语音模型约 384MB 仍首次下载，不打进安装包。
- [x] **MCP 绝对路径**（2026-12-16）：清单与示例配置全
      `${CORE_HOME}` 占位；作者 config 已迁移（备份留本机），
      清单 13 文件哈希本机全过。filesystem 限定根收回 Core 目录。
- [x] **干净目录冒烟**（2026-12-16）：全新克隆 .py=0、三件套齐、
      示例配置与清单逐项一致；真机部署 2.3.0 热键注册成功，
      Rust 测试 119 过。干净 Windows 机器全流程（装模型/MCP/填
      key）仍待 GitHub Actions 或第二台机器验证。
- [ ] **GitHub 授权推送**：等用户授权后建仓推送，推送前再跑一次
      上面的密钥扫描确认。
