//! 本机应用盘点 + 常用应用适配层（2026-12-17 用户反馈：管家不深度
//! 绑定本机、让它播音乐说不会）。
//!
//! 三件事：
//! 1. 盘点：开始菜单快捷方式（解析 .lnk 目标）+ Get-StartApps +
//!    注册表卸载项/App Paths + 常见安装路径，缓存到
//!    ~/.wbagent/apps_cache.json（24 小时），模型随时可查本机装了啥。
//! 2. 分类适配：音乐/浏览器/聊天/办公/视频/文件/代码等类别按已知
//!    应用名识别；每个类别有动作模板（打开、带搜索词打开、协议直达）。
//! 3. 意图路由素材：list_apps / open_app / play_music 三个工具的后端。
//!    日常需求（播音乐、打开微信、搜网页）先查已装应用再执行，
//!    多个候选时返回清单让模型问用户选哪个，禁止回「不会」。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use super::store::Paths;

#[derive(Clone, Debug)]
pub struct AppEntry {
    pub name: String,
    pub path: String,   // exe 完整路径或 AppID/协议，可能为空
    pub source: String, // startmenu/startapps/registry/apppaths/common
    pub category: String,
}

const CACHE_TTL_SECS: u64 = 24 * 3600;

/// 类别识别表：(类别, 名称关键词小写)。顺序即优先级。
const CATEGORIES: &[(&str, &[&str])] = &[
    ("音乐", &["网易云音乐", "qq音乐", "酷狗", "酷我", "spotify", "apple music", "foobar", "aimp", "musicbee", "千千", "咪咕音乐", "汽水音乐"]),
    ("视频", &["哔哩哔哩", "bilibili", "爱奇艺", "腾讯视频", "优酷", "potplayer", "vlc", "mpv", "芒果tv", "抖音"]),
    ("聊天", &["微信", "weixin", "wechat", "qq", "钉钉", "飞书", "telegram", "discord", "企业微信", "tim"]),
    ("浏览器", &["chrome", "edge", "firefox", "浏览器", "arc", "brave", "opera"]),
    ("办公", &["word", "excel", "powerpoint", "wps", "office", "onenote", "outlook", "腾讯文档", "notion", "obsidian", "typora"]),
    ("文件", &["资源管理器", "everything", "listary", "explorer", "7-zip", "winrar", "bandizip"]),
    ("代码", &["visual studio code", "vscode", "codex", "cursor", "idea", "pycharm", "webstorm", "git", "windows terminal", "powershell"]),
    ("游戏", &["steam", "epic", "wegame", "原神", "minecraft"]),
    ("图片", &["photoshop", "lightroom", "看图", "paint", "画图", "snipaste", "pixpin"]),
];

pub fn categorize(name: &str, path: &str) -> String {
    let hay = format!("{} {}", name.to_lowercase(), path.to_lowercase());
    for (cat, keys) in CATEGORIES {
        if keys.iter().any(|k| hay.contains(k)) {
            return cat.to_string();
        }
    }
    "其他".into()
}

/// 盘点脚本：只读。输出每行 name\tpath\tsource。
const INVENTORY_PS: &str = r#"
$ErrorActionPreference='SilentlyContinue'
[Console]::OutputEncoding=[Text.Encoding]::UTF8
$seen=@{}
function Emit($n,$p,$s){ if($n -and -not $seen.ContainsKey($n.ToLower())){ $seen[$n.ToLower()]=$true; "$n`t$p`t$s" } }
# 开始菜单快捷方式（用户+公共），解析 .lnk 目标
$ws=New-Object -ComObject WScript.Shell
$desktopDirs=@([Environment]::GetFolderPath('Desktop'),[Environment]::GetFolderPath('CommonDesktopDirectory'),'D:\桌面（D盘：）') | Where-Object { $_ -and (Test-Path $_) } | Select-Object -Unique
foreach($dir in $desktopDirs){
  Get-ChildItem $dir -Filter *.lnk -ErrorAction SilentlyContinue | ForEach-Object {
    try{ $t=$ws.CreateShortcut($_.FullName).TargetPath; if($t -match '\.exe$'){ Emit $_.BaseName $t 'desktop' } }catch{}
  }
}
foreach($dir in @("$env:APPDATA\Microsoft\Windows\Start Menu\Programs","$env:ProgramData\Microsoft\Windows\Start Menu\Programs")){
  Get-ChildItem $dir -Recurse -Filter *.lnk -ErrorAction SilentlyContinue | ForEach-Object {
    try{ $t=$ws.CreateShortcut($_.FullName).TargetPath; if($t -match '\.exe$'){ Emit $_.BaseName $t 'startmenu' } }catch{}
  }
}
# Get-StartApps（商店应用等）
Get-StartApps | ForEach-Object { Emit $_.Name $_.AppID 'startapps' }
# Toonflow Electrobun 安装缺少快捷方式时，核对安装标识和启动器
$root='D:\Toonflow'
$launcher=Join-Path $root 'app\Resources\app\startupLauncher.exe'
if(Test-Path -LiteralPath $launcher -PathType Leaf){
  $meta=Get-Content -LiteralPath (Join-Path $root '.electrobun-uninstall.json') -Raw -Encoding UTF8 | ConvertFrom-Json
  if($meta.identifier -eq 'local.toonflow.desktop'){ Emit 'Toonflow' $launcher 'common' }
}
$peace='D:\WeGameApps\rail_apps\wgprojectm(2002291)\WeGameLauncher\launcher.exe'
if(Test-Path -LiteralPath $peace -PathType Leaf){ Emit '和平精英PC模拟器' $peace 'common' }
# 注册表卸载项
foreach($k in @('HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*','HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*','HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*')){
  Get-ItemProperty $k -ErrorAction SilentlyContinue | Where-Object { $_.DisplayName } | ForEach-Object {
    $p=''
    if($_.DisplayIcon -match '^"?([^",]+\.exe)'){ $p=$Matches[1] }
    elseif($_.InstallLocation){ $p=$_.InstallLocation }
    Emit $_.DisplayName $p 'registry'
  }
}
# App Paths
Get-ChildItem 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths' -ErrorAction SilentlyContinue | ForEach-Object {
  $v=(Get-ItemProperty $_.PSPath).'(default)'; if($v){ Emit $_.PSChildName $v 'apppaths' }
}
# 常见路径兜底（微信等）
foreach($p in @('C:\Program Files\Tencent\Weixin\Weixin.exe','C:\Program Files (x86)\Tencent\WeChat\WeChat.exe')){
  if(Test-Path $p){ Emit ([IO.Path]::GetFileNameWithoutExtension($p)) $p 'common' }
}
"#;

fn run_inventory() -> Vec<AppEntry> {
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", INVENTORY_PS]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output();
    let Ok(out) = out else { return Vec::new() };
    if !out.status.success() {return Vec::new()}
    let text = String::from_utf8_lossy(&out.stdout);
    parse_inventory(&text)
}

pub fn parse_inventory(text: &str) -> Vec<AppEntry> {
    let mut apps = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let (name, path, source) = (parts[0].trim(), parts[1].trim(), parts[2].trim());
        if name.is_empty() || name.chars().count() > 80 {
            continue;
        }
        // 过滤卸载器/帮助等噪音
        let low = name.to_lowercase();
        if low.contains("uninstall") || low.contains("卸载") || low.contains("帮助") {
            continue;
        }
        apps.push(AppEntry {
            category: categorize(name, path),
            name: name.to_string(),
            path: path.to_string(),
            source: source.to_string(),
        });
    }
    apps
}

fn cache_path(paths: &Paths) -> PathBuf {
    paths.agent_dir.join("apps_cache.json")
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn load_cache(paths: &Paths) -> Option<Vec<AppEntry>> {
    let text = std::fs::read_to_string(cache_path(paths)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    if v["version"] != 2 { return None; }
    let ts = v["ts"].as_u64()?;
    if now_secs().saturating_sub(ts) > CACHE_TTL_SECS {
        return None;
    }
    let arr = v["apps"].as_array()?;
    Some(
        arr.iter()
            .filter_map(|a| {
                Some(AppEntry {
                    name: a["name"].as_str()?.to_string(),
                    path: a["path"].as_str().unwrap_or("").to_string(),
                    source: a["source"].as_str().unwrap_or("cache").to_string(),
                    category: a["category"].as_str().unwrap_or("其他").to_string(),
                })
            })
            .collect(),
    )
}

fn save_cache(paths: &Paths, apps: &[AppEntry]) {
    let v = json!({
        "version": 2, "ts": now_secs(),
        "apps": apps.iter().map(|a| json!({
            "name": a.name, "path": a.path, "source": a.source, "category": a.category
        })).collect::<Vec<_>>()
    });
    let _ = std::fs::create_dir_all(&paths.agent_dir);
    let _ = std::fs::write(cache_path(paths), v.to_string());
}

/// 拿应用清单：内存/文件缓存优先，过期重新盘点。force=true 强制刷新。
pub fn inventory(paths: &Paths, force: bool) -> Vec<AppEntry> {
    static MEM: Mutex<Option<(u64, Vec<AppEntry>)>> = Mutex::new(None);
    if !force {
        if let Ok(guard) = MEM.lock() {
            if let Some((ts, apps)) = &*guard {
                if now_secs().saturating_sub(*ts) < CACHE_TTL_SECS && !apps.is_empty() {
                    return apps.clone();
                }
            }
        }
        if let Some(apps) = load_cache(paths) {
            if !apps.is_empty() {
                if let Ok(mut guard) = MEM.lock() {
                    *guard = Some((now_secs(), apps.clone()));
                }
                return apps;
            }
        }
    }
    let apps = run_inventory();
    if !apps.is_empty() {
        save_cache(paths, &apps);
        if let Ok(mut guard) = MEM.lock() {
            *guard = Some((now_secs(), apps.clone()));
        }
    }
    apps
}

/// 按名字模糊找应用：精确 > 前缀 > 包含；同分优先有 exe 路径的。
pub fn find_apps<'a>(apps: &'a [AppEntry], query: &str) -> Vec<&'a AppEntry> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    // 常用别名
    let aliases: &[(&str, &str)] = &[
        ("和平精英模拟器", "和平精英pc模拟器"), ("画布", "toonflow"), ("微信", "weixin"), ("浏览器", ""), ("音乐", ""), ("网易云", "网易云音乐"),
        ("vscode", "visual studio code"), ("代码编辑器", "visual studio code"),
    ];
    let mut scored: Vec<(i32, &AppEntry)> = apps
        .iter()
        .filter_map(|a| {
            let name = a.name.to_lowercase();
            let path = a.path.to_lowercase();
            let mut score = 0;
            if name == q {
                score = 100;
            } else if name.starts_with(&q) {
                score = 80;
            } else if name.contains(&q) {
                score = 60;
            } else if path.contains(&q) {
                score = 40;
            }
            for (alias, target) in aliases {
                if q == *alias && !target.is_empty() && (name.contains(target) || path.contains(target)) {
                    score = score.max(90);
                }
            }
            if score == 0 {
                return None;
            }
            if a.path.to_lowercase().ends_with(".exe") {
                score += 5;
            }
            Some((score, a))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    scored.into_iter().map(|(_, a)| a).collect()
}

pub fn by_category<'a>(apps: &'a [AppEntry], category: &str) -> Vec<&'a AppEntry> {
    apps.iter().filter(|a| a.category == category).collect()
}

/// 类别动作模板：带搜索词打开时的启动参数/协议。
/// 返回 Some(启动目标) 表示可直达搜索；None 表示只能打开应用再接管操作。
pub fn search_target(app: &AppEntry, query: &str) -> Option<String> {
    let name = app.name.to_lowercase();
    let q = url_encode(query);
    if name.contains("spotify") {
        return Some(format!("spotify:search:{q}"));
    }
    if name.contains("网易云") {
        // 网易云音乐协议：orpheus://search?keyword=
        return Some(format!("orpheus://search?keyword={q}"));
    }
    if app.category == "浏览器" {
        return Some(format!("https://www.bing.com/search?q={q}"));
    }
    if name.contains("哔哩哔哩") || name.contains("bilibili") {
        return Some(format!("https://search.bilibili.com/all?keyword={q}"));
    }
    None
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 启动命令（走执行引擎审批链）：exe 经 explorer.exe 脱离启动
/// （2026-12-17 实证：run_command 的 PowerShell 在 Job Object 里，
/// KILL_ON_JOB_CLOSE 会把 Start-Process 拉起的软件一起回收，
/// QQ音乐起来约30秒消失；explorer 拉起的同软件60秒后仍在）。
/// AppID/协议/URL 用 Start-Process 打开；带参数时拼 ArgumentList。
pub fn launch_command(app: &AppEntry, target: Option<&str>) -> String {
    let esc = |s: &str| s.replace('\'', "''");
    if let Some(t) = target {
        if t.starts_with("http") || t.contains("://") || t.starts_with("spotify:") {
            return format!("Start-Process '{}'", esc(t));
        }
        // 普通参数（如文件路径）传给 exe
        return format!(
            "Start-Process -FilePath '{}' -ArgumentList '{}'",
            esc(&app.path),
            esc(t)
        );
    }
    if app.path.to_lowercase().ends_with(".exe") && Path::new(&app.path).exists() {
        format!("Start-Process explorer.exe -ArgumentList '{}'", esc(&app.path))
    } else if !app.path.is_empty() {
        // AppID（商店应用）走 shell:AppsFolder
        format!("Start-Process 'shell:AppsFolder\\{}'", esc(&app.path))
    } else {
        format!("Start-Process '{}'", esc(&app.name))
    }
}

/// 进程名（验证是否真的打开）：exe 文件名去扩展名。
pub fn process_name(app: &AppEntry) -> Option<String> {
    let p = Path::new(&app.path);
    if app.path.to_lowercase().ends_with(".exe") {
        p.file_stem().map(|s| s.to_string_lossy().to_string())
    } else {
        None
    }
}

pub fn summarize(apps: &[AppEntry]) -> String {
    let mut cats: Vec<String> = Vec::new();
    for (cat, _) in CATEGORIES {
        let list = by_category(apps, cat);
        if !list.is_empty() {
            let names: Vec<&str> = list.iter().take(6).map(|a| a.name.as_str()).collect();
            cats.push(format!("{cat}: {}", names.join("、")));
        }
    }
    format!(
        "本机共盘点到 {} 个应用。\n{}",
        apps.len(),
        cats.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<AppEntry> {
        parse_inventory(
            "网易云音乐\tC:\\Program Files\\Netease\\CloudMusic\\cloudmusic.exe\tstartmenu\n\
             QQ音乐\tC:\\Program Files\\Tencent\\QQMusic\\QQMusic.exe\tstartmenu\n\
             微信\tC:\\Program Files\\Tencent\\Weixin\\Weixin.exe\tcommon\n\
             Google Chrome\tC:\\Program Files\\Google\\Chrome\\Application\\chrome.exe\tstartmenu\n\
             卸载网易云音乐\tC:\\x\\unins.exe\tstartmenu\n\
             Microsoft Word\tC:\\Program Files\\Microsoft Office\\WINWORD.EXE\tstartmenu\n",
        )
    }

    #[test]
    fn parse_and_categorize() {
        let apps = sample();
        assert_eq!(apps.len(), 5); // 卸载项被过滤
        assert_eq!(by_category(&apps, "音乐").len(), 2);
        assert_eq!(by_category(&apps, "聊天").len(), 1);
        assert_eq!(by_category(&apps, "浏览器").len(), 1);
    }

    #[test]
    fn find_by_alias_and_name() {
        let apps = sample();
        let hits = find_apps(&apps, "微信");
        assert_eq!(hits[0].name, "微信");
        let hits = find_apps(&apps, "网易云");
        assert_eq!(hits[0].name, "网易云音乐");
    }

    #[test]
    fn music_search_target() {
        let apps = sample();
        let ncm = &apps[0];
        let t = search_target(ncm, "周杰伦 晴天").unwrap();
        assert!(t.starts_with("orpheus://search?keyword="));
        assert!(t.contains("%E5%91%A8")); // 周 已编码
        // QQ音乐无已知协议 → None，走打开+接管
        assert!(search_target(&apps[1], "晴天").is_none());
    }

    #[test]
    fn launch_command_escapes() {
        let apps = sample();
        let cmd = launch_command(&apps[2], None);
        assert!(cmd.contains("explorer.exe") && cmd.contains("Weixin.exe"));
        let cmd = launch_command(&apps[0], Some("orpheus://search?keyword=x"));
        assert_eq!(cmd, "Start-Process 'orpheus://search?keyword=x'");
    }
}
