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
