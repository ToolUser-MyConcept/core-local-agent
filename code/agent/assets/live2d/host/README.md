# 动效宿主 host（源码）

`host.cs` 是动效 WebView2 宿主的全部源码（纯 Win32 窗口 +
CoreWebView2Controller，无 WinForms），与旧二进制接口完全兼容：

- 启动参数：`host.exe <x> <y> <w> <h> <viewer.html> <model> [expr] [breath]`
- 标准输出：就绪时打印 `READY ok=True`，错误打印 `ERR ...`
- 标准输入命令：`start` / `stop` / `js <代码>` / `parent <hwnd>` /
  `move <x> <y> <w> <h>` / `show` / `hide` / `top` / `quit`
- 状态桥：`~/.wbagent/soul_state.txt`，状态集 idle/listening/thinking/speaking
- 透明机制：与面板一致的色键 `#2A2A33`，页面以此色为底

编译（Windows）：运行同目录 `build.ps1`，自动从 NuGet 官方源下载
Microsoft.Web.WebView2 SDK 并用系统自带 csc 编译出 `host.exe`。
运行时还需要系统装有 WebView2 Runtime（Win11 自带，Win10 多数已装）。
