# -*- coding: utf-8 -*-
"""主机智能体看门狗：盯主进程，崩溃/假死自动拉起，主动退出不拉起。

- 独立进程，单实例锁；开机自启拉起的是它，它再拉起主机智能体。
- 心跳由 UI 主循环写（_poll 节流 2 秒）：主循环假死心跳就停。
- 设置里主动退出会写 user_exit.flag，看门狗见标记即退出，不拉起。
- 1 分钟内拉起 3 次仍死：退避 5 分钟再试，防死循环。
"""
import ctypes
import json
import os
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
AGENT_PY = os.path.join(HERE, "agent.py")
AGENT_DIR = os.path.join(os.path.expanduser("~"), ".wbagent")
HEARTBEAT = os.path.join(AGENT_DIR, "heartbeat.json")
EXIT_FLAG = os.path.join(AGENT_DIR, "user_exit.flag")
LOG_PATH = os.path.join(AGENT_DIR, "watchdog.log")
MUTEX_NAME = "CoreLocalAgentWatchdog"
RUN_KEY = r"Software\Microsoft\Windows\CurrentVersion\Run"
RUN_NAME = "CoreLocalAgent"
HUNG_AFTER = 15        # 心跳超过这么久没更新算假死
LAUNCH_GRACE = 25      # 拉起后等首个心跳的宽限
BACKOFF_AFTER = 3      # 60 秒内拉起这么多次仍死就退避
BACKOFF_SECS = 300

_k32 = ctypes.WinDLL("kernel32", use_last_error=True)


def _pythonw():
    exe = sys.executable or ""
    if exe.lower().endswith("python.exe"):
        cand = exe[:-len("python.exe")] + "pythonw.exe"
        if os.path.exists(cand):
            return cand
    return exe


def log(msg):
    try:
        os.makedirs(AGENT_DIR, exist_ok=True)
        if os.path.exists(LOG_PATH) and os.path.getsize(LOG_PATH) > 512 * 1024:
            try:
                os.replace(LOG_PATH, LOG_PATH + ".1")
            except OSError:
                pass
        with open(LOG_PATH, "a", encoding="utf-8") as f:
            f.write("%s %s\n" % (time.strftime("%Y-%m-%d %H:%M:%S"), msg))
    except Exception:
        pass


def write_heartbeat():
    try:
        os.makedirs(AGENT_DIR, exist_ok=True)
        tmp = HEARTBEAT + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump({"pid": os.getpid(), "ts": time.time()}, f)
        os.replace(tmp, HEARTBEAT)
    except Exception:
        pass


def read_heartbeat():
    try:
        with open(HEARTBEAT, "r", encoding="utf-8") as f:
            d = json.load(f)
        return int(d["pid"]), float(d["ts"])
    except Exception:
        return None, 0.0


def mark_user_exit():
    try:
        os.makedirs(AGENT_DIR, exist_ok=True)
        with open(EXIT_FLAG, "w", encoding="utf-8") as f:
            f.write(time.strftime("%Y-%m-%d %H:%M:%S"))
    except Exception:
        pass


def clear_user_exit():
    try:
        os.remove(EXIT_FLAG)
    except OSError:
        pass


def pid_alive(pid):
    if not pid:
        return False
    h = _k32.OpenProcess(0x1000, False, pid)  # QUERY_LIMITED_INFORMATION
    if not h:
        return False
    try:
        code = ctypes.c_ulong(0)
        ok = _k32.GetExitCodeProcess(h, ctypes.byref(code))
        return bool(ok) and code.value == 259  # STILL_ACTIVE
    finally:
        _k32.CloseHandle(h)


def kill_pid(pid):
    h = _k32.OpenProcess(0x0001, False, pid)  # TERMINATE
    if h:
        try:
            _k32.TerminateProcess(h, 1)
        finally:
            _k32.CloseHandle(h)


def ensure_running():
    """主机智能体启动时调用：确保看门狗在跑（单实例锁防重复）。"""
    try:
        subprocess.Popen(
            [_pythonw(), os.path.join(HERE, "watchdog.py")],
            cwd=HERE, close_fds=True,
            creationflags=0x00000008 | 0x00000200)  # DETACHED | NEW_GROUP
    except Exception:
        pass


def autostart_enabled():
    try:
        import winreg
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, RUN_KEY) as k:
            val, _ = winreg.QueryValueEx(k, RUN_NAME)
            return bool(val)
    except OSError:
        return False


def set_autostart(on):
    import winreg
    with winreg.CreateKey(winreg.HKEY_CURRENT_USER, RUN_KEY) as k:
        if on:
            winreg.SetValueEx(k, RUN_NAME, 0, winreg.REG_SZ,
                              '"%s" "%s"' % (_pythonw(),
                                             os.path.join(HERE, "watchdog.py")))
        else:
            try:
                winreg.DeleteValue(k, RUN_NAME)
            except OSError:
                pass
    log("autostart %s" % ("on" if on else "off"))


def _launch():
    p = subprocess.Popen([_pythonw(), AGENT_PY], cwd=HERE, close_fds=True,
                         creationflags=0x00000008 | 0x00000200)
    log("launched agent pid=%d" % p.pid)
    return p.pid


def main():
    _k32.CreateMutexW.restype = ctypes.c_void_p
    h = _k32.CreateMutexW(None, True, MUTEX_NAME)
    if h and ctypes.get_last_error() == 183:  # ERROR_ALREADY_EXISTS
        return
    log("watchdog start pid=%d" % os.getpid())
    launches = []
    cooldown_until = 0.0
    launched_pid, launched_at = None, 0.0
    healthy_since = None
    while True:
        try:
            if os.path.exists(EXIT_FLAG):
                log("user exit flag seen, watchdog stops")
                return
            pid, ts = read_heartbeat()
            now = time.time()
            alive = pid_alive(pid)
            fresh = alive and (now - ts) < HUNG_AFTER
            if fresh:
                if healthy_since is None:
                    healthy_since = now
                if now - healthy_since > 120:
                    launches = []      # 稳定运行 2 分钟，崩溃计数清零
                launched_pid = pid
            else:
                healthy_since = None
                waiting = (now - launched_at < LAUNCH_GRACE
                           and pid != launched_pid)
                if alive and not waiting:
                    log("agent hung pid=%d heartbeat age=%.0fs, killing"
                        % (pid, now - ts))
                    kill_pid(pid)
                    time.sleep(1)
                    alive = False
                if not alive and not waiting:
                    if now < cooldown_until:
                        pass
                    else:
                        launches = [t for t in launches if now - t < 60]
                        if len(launches) >= BACKOFF_AFTER:
                            cooldown_until = now + BACKOFF_SECS
                            launches = []
                            log("crash loop: %d launches in 60s, backoff %ds"
                                % (BACKOFF_AFTER, BACKOFF_SECS))
                        else:
                            if pid and pid != launched_pid:
                                log("agent dead pid=%d, relaunching" % pid)
                            launched_pid = _launch()
                            launched_at = now
                            launches.append(now)
        except Exception as e:
            log("watchdog error: %r" % (e,))
        time.sleep(1)


if __name__ == "__main__":
    main()
