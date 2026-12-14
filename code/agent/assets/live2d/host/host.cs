// Live2D 透明宿主 v2：纯 Win32 窗口 + CoreWebView2Controller。
// 不用 WinForms Form（Form 感知父窗变化会重建句柄，导致跨进程 SetParent 失效）。
// 支持 parent <hwnd> 挂为面板子窗口：透明底直接透传面板毛玻璃像素，零接缝。
using System;
using System.Collections.Concurrent;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Threading;
using Microsoft.Web.WebView2.Core;

static class N
{
    public delegate IntPtr WndProc(IntPtr h, uint m, IntPtr w, IntPtr l);
    [StructLayout(LayoutKind.Sequential)] public struct MSG { public IntPtr hwnd; public uint message; public IntPtr wParam, lParam; public uint time; public int x, y; }
    [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)] public struct WNDCLASS
    { public uint style; public IntPtr lpfnWndProc; public int cbClsExtra, cbWndExtra; public IntPtr hInstance, hIcon, hCursor, hbrBackground; public string lpszMenuName, lpszClassName; }
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern ushort RegisterClass(ref WNDCLASS wc);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr CreateWindowEx(uint ex, string cls, string title, uint style, int x, int y, int w, int h, IntPtr parent, IntPtr menu, IntPtr inst, IntPtr param);
    [DllImport("user32.dll")] public static extern IntPtr DefWindowProc(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool GetMessage(out MSG m, IntPtr h, uint a, uint b);
    [DllImport("user32.dll")] public static extern bool TranslateMessage(ref MSG m);
    [DllImport("user32.dll")] public static extern IntPtr DispatchMessage(ref MSG m);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern void PostQuitMessage(int c);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
    [DllImport("user32.dll")] public static extern IntPtr SetParent(IntPtr c, IntPtr p);
    [DllImport("user32.dll")] public static extern IntPtr GetParent(IntPtr h);
    [DllImport("user32.dll")] public static extern int GetWindowLong(IntPtr h, int i);
    [DllImport("user32.dll")] public static extern int SetWindowLong(IntPtr h, int i, int v);
    [DllImport("user32.dll")] public static extern bool MapWindowPoints(IntPtr from, IntPtr to, ref POINT pts, uint n);
    [DllImport("user32.dll")] public static extern bool SetWindowCompositionAttribute(IntPtr h, ref WINCOMPATTRDATA d);
    [StructLayout(LayoutKind.Sequential)] public struct ACCENT_POLICY { public int AccentState, AccentFlags, GradientColor, AnimationId; }
    [StructLayout(LayoutKind.Sequential)] public struct WINCOMPATTRDATA { public int Attribute; public IntPtr Data; public int SizeOfData; }
    [DllImport("kernel32.dll")] public static extern IntPtr GetModuleHandle(string n);
    public const uint WM_APP = 0x8000;
    public const uint WM_DESTROY = 0x0002;
    public static readonly IntPtr HWND_TOPMOST = new IntPtr(-1);
    public const uint SWP_NOMOVE = 0x2, SWP_NOSIZE = 0x1, SWP_NOACTIVATE = 0x10;
}

class Host
{
    public IntPtr hwnd;
    CoreWebView2Controller ctl;
    CoreWebView2 Core { get { return ctl == null ? null : ctl.CoreWebView2; } }
    IntPtr parentHwnd = IntPtr.Zero;
    Rectangle lastScreen = Rectangle.Empty;
    bool startWanted = false;
    readonly ConcurrentQueue<Action> q = new ConcurrentQueue<Action>();
    N.WndProc proc; // 防 GC

    public Host(string[] a)
    {
        int x = int.Parse(a[0]), y = int.Parse(a[1]), w = int.Parse(a[2]), h = int.Parse(a[3]);
        string viewer = a[4], model = a[5];
        string expr = a.Length > 6 ? a[6] : "10";
        string breath = a.Length > 7 ? a[7] : "0";
        lastScreen = new Rectangle(x, y, w, h);

        proc = Wnd;
        var wc = new N.WNDCLASS();
        wc.lpfnWndProc = Marshal.GetFunctionPointerForDelegate(proc);
        wc.hInstance = N.GetModuleHandle(null);
        wc.lpszClassName = "L2DHostWnd";
        wc.hbrBackground = IntPtr.Zero; // 不画背景
        N.RegisterClass(ref wc);
        hwnd = N.CreateWindowEx(0x00080000 | 0x00000008, "L2DHostWnd", "l2dhost", 0x80000000 /*WS_POPUP*/,
            x, y, w, h, IntPtr.Zero, IntPtr.Zero, wc.hInstance, IntPtr.Zero);
        // 纯模糊无白罩 acrylic：给窗口真实表面供 WebView2 子窗合成；白罩由面板自身提供
        EnableAcrylic();
        N.SetWindowPos(hwnd, N.HWND_TOPMOST, 0, 0, 0, 0, N.SWP_NOMOVE | N.SWP_NOSIZE | N.SWP_NOACTIVATE);
        N.ShowWindow(hwnd, 5 /*SW_SHOW*/);

        string root = System.IO.Path.GetDirectoryName(viewer);
        string udf = System.IO.Path.Combine(System.IO.Path.GetDirectoryName(System.Reflection.Assembly.GetExecutingAssembly().Location), "host.exe.WebView2");
        SynchronizationContext.SetSynchronizationContext(new UiCtx(this));
        Post(() => InitAsync(root, udf, viewer, model, expr, breath, w, h));

        N.MSG m;
        while (N.GetMessage(out m, IntPtr.Zero, 0, 0))
        {
            N.TranslateMessage(ref m);
            N.DispatchMessage(ref m);
        }
    }

    class UiCtx : SynchronizationContext
    {
        readonly Host h;
        public UiCtx(Host h) { this.h = h; }
        public override void Post(SendOrPostCallback d, object s) { h.Post(() => d(s)); }
    }

    async void InitAsync(string root, string udf, string viewer, string model, string expr, string breath, int w, int h)
    {
        try
        {
            var env = await CoreWebView2Environment.CreateAsync(null, udf, null);
            ctl = await env.CreateCoreWebView2ControllerAsync(hwnd);
            ctl.DefaultBackgroundColor = Color.FromArgb(0, 0, 0, 0);
            ctl.Bounds = new Rectangle(0, 0, w, h);
            Core.PermissionRequested += (s, e) => {
                if (e.PermissionKind == CoreWebView2PermissionKind.Microphone)
                    e.State = CoreWebView2PermissionState.Allow;
            };
            Core.SetVirtualHostNameToFolderMapping("l2d.local", root, CoreWebView2HostResourceAccessKind.Allow);
            string relViewer = new Uri(root + System.IO.Path.DirectorySeparatorChar).MakeRelativeUri(new Uri(viewer)).ToString();
            string relModel = new Uri(root + System.IO.Path.DirectorySeparatorChar).MakeRelativeUri(new Uri(model)).ToString();
            string url = "https://l2d.local/" + relViewer + "?model=" + Uri.EscapeDataString(relModel)
                + "&expr=" + expr + "&breath=" + breath + "&fps=30&tex=1024"
                + "&cb=" + DateTimeOffset.UtcNow.ToUnixTimeSeconds();
            Core.Navigate(url);
            // start 可能早于页面加载到达（落在空白页）：加载完成后补放
            Core.NavigationCompleted += (s, e) => Post(() => {
                if (startWanted && Core != null) Core.ExecuteScriptAsync("window.live2dStart && window.live2dStart()");
            });
            Console.WriteLine("READY ok=True");
            new Thread(Pump) { IsBackground = true }.Start();
        }
        catch (Exception ex) { Console.WriteLine("ERR init " + ex.Message); }
    }

    IntPtr Wnd(IntPtr h, uint msg, IntPtr w, IntPtr l)
    {
        if (msg == N.WM_APP + 1)
        {
            Action act;
            while (q.TryDequeue(out act)) { try { act(); } catch (Exception ex) { Console.WriteLine("ERR " + ex.Message); } }
            return IntPtr.Zero;
        }
        if (msg == N.WM_DESTROY) { N.PostQuitMessage(0); return IntPtr.Zero; }
        return N.DefWindowProc(h, msg, w, l);
    }

    void Post(Action act) { q.Enqueue(act); N.PostMessage(hwnd, N.WM_APP + 1, IntPtr.Zero, IntPtr.Zero); }

    void EnableAcrylic()
    {
        // 未挂父窗前的兜底：纯模糊无白罩（面板自身已有白罩）
        var pol = new N.ACCENT_POLICY { AccentState = 4, AccentFlags = 0, GradientColor = 0x00FFFFFF, AnimationId = 0 };
        ApplyAccent(pol);
    }

    void ApplyAccent(N.ACCENT_POLICY pol)
    {
        int sz = Marshal.SizeOf(pol);
        IntPtr ptr = Marshal.AllocHGlobal(sz);
        Marshal.StructureToPtr(pol, ptr, false);
        var data = new N.WINCOMPATTRDATA { Attribute = 19, Data = ptr, SizeOfData = sz };
        N.SetWindowCompositionAttribute(hwnd, ref data);
        Marshal.FreeHGlobal(ptr);
    }

    void ApplyBounds()
    {
        if (lastScreen.IsEmpty) return;
        if (parentHwnd != IntPtr.Zero)
        {
            var p1 = new N.POINT { X = lastScreen.X, Y = lastScreen.Y };
            var p2 = new N.POINT { X = lastScreen.Right, Y = lastScreen.Bottom };
            // 屏幕坐标 -> 父窗客户区坐标
            N.MapWindowPoints(IntPtr.Zero, parentHwnd, ref p1, 1);
            N.MapWindowPoints(IntPtr.Zero, parentHwnd, ref p2, 1);
            N.SetWindowPos(hwnd, IntPtr.Zero, p1.X, p1.Y, p2.X - p1.X, p2.Y - p1.Y, N.SWP_NOACTIVATE);
        }
        else N.SetWindowPos(hwnd, IntPtr.Zero, lastScreen.X, lastScreen.Y, lastScreen.Width, lastScreen.Height, N.SWP_NOACTIVATE);
        if (ctl != null) ctl.Bounds = new Rectangle(0, 0, lastScreen.Width, lastScreen.Height);
    }

    void SetParentHwnd(IntPtr p)
    {
        IntPtr ret = N.SetParent(hwnd, p);
        parentHwnd = p;
        // 补 WS_CHILD、去 WS_POPUP，子窗语义才完整（裁剪/坐标/Z序）
        int st = N.GetWindowLong(hwnd, -16);
        N.SetWindowLong(hwnd, -16, (st & ~unchecked((int)0x80000000)) | 0x40000000);
        N.SetWindowPos(hwnd, IntPtr.Zero, 0, 0, 0, 0, N.SWP_NOMOVE | N.SWP_NOSIZE | N.SWP_NOACTIVATE | 0x0020 /*FRAMECHANGED*/);
        N.SetWindowLong(hwnd, -20, N.GetWindowLong(hwnd, -20) & ~0x00000008); // 去 TOPMOST
        ApplyAccent(new N.ACCENT_POLICY { AccentState = 0, AccentFlags = 0, GradientColor = 0, AnimationId = 0 });
        ApplyBounds();
        try { System.IO.File.AppendAllText(System.IO.Path.Combine(AppDomain.CurrentDomain.BaseDirectory, "host_dbg.txt"),
            DateTime.Now.ToString("HH:mm:ss") + " parent ret=" + ret + " childstyle=" + ((N.GetWindowLong(hwnd, -16) & 0x40000000) != 0) + "\n"); } catch { }
    }

    void Pump()
    {
        string line;
        while ((line = Console.In.ReadLine()) != null)
        {
            line = line.Trim();
            if (line.Length == 0) continue;
            string[] p = line.Split(new[] { ' ' }, 2);
            string cmd = p[0], arg = p.Length > 1 ? p[1] : "";
            try
            {
                if (cmd == "quit") { Post(() => N.PostQuitMessage(0)); return; }
                if (cmd == "move")
                {
                    string[] s = arg.Split(' ');
                    var r = new Rectangle(int.Parse(s[0]), int.Parse(s[1]), int.Parse(s[2]), int.Parse(s[3]));
                    Post(() => { lastScreen = r; ApplyBounds(); });
                    continue;
                }
                if (cmd == "parent") { var ph = new IntPtr(long.Parse(arg)); Post(() => SetParentHwnd(ph)); continue; }
                if (cmd == "show") { Post(() => N.ShowWindow(hwnd, 5)); continue; }
                if (cmd == "hide") { Post(() => N.ShowWindow(hwnd, 0)); continue; }
                if (cmd == "top") { Post(() => { if (parentHwnd == IntPtr.Zero) N.SetWindowPos(hwnd, N.HWND_TOPMOST, 0, 0, 0, 0, N.SWP_NOMOVE | N.SWP_NOSIZE | N.SWP_NOACTIVATE); }); continue; }
                string js = null;
                if (cmd == "start") { startWanted = true; js = "window.live2dStart && window.live2dStart()"; }
                else if (cmd == "stop") { startWanted = false; js = "window.live2dStop && window.live2dStop()"; }
                else if (cmd == "breath") js = "window.live2dSetBreath && window.live2dSetBreath(" + (arg == "1" ? "true" : "false") + ")";
                else if (cmd == "interval") js = "window.live2dSetExprInterval && window.live2dSetExprInterval(" + int.Parse(arg) + ")";
                else if (cmd == "expr") js = "window.live2dExpression && window.live2dExpression('" + arg.Replace("'", "") + "')";
                if (cmd == "js")
                {
                    var code = arg;
                    Post(async () => {
                        try {
                            if (Core != null) {
                                var res = await Core.ExecuteScriptAsync(code);
                                Console.WriteLine("JSRES " + res);
                            }
                        } catch (Exception ex) { Console.WriteLine("ERR js " + ex.Message); }
                    });
                    continue;
                }
                if (js != null) { var j = js; Post(() => { if (Core != null) Core.ExecuteScriptAsync(j); }); }
            }
            catch (Exception ex) { Console.WriteLine("ERR " + ex.Message); }
        }
    }
}

static class Program
{
    [STAThread]
    static void Main(string[] a)
    {
        if (a.Length < 6) { Console.WriteLine("usage: host x y w h viewer.html model3.json [expr] [breath]"); return; }
        new Host(a);
    }
}
