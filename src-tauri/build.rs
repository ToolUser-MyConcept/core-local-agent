use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    // 构建信息进二进制：状态页显示版本+构建时间+短哈希，
    // 解决「更新了但版本号不变、看不出是哪一版」（2026-12-16 Codex 测验）。
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    println!("cargo:rustc-env=CORE_BUILD_TIME={secs}");
    let hash = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=CORE_BUILD_HASH={hash}");
    println!("cargo:rerun-if-changed=../.git/HEAD");
    tauri_build::build()
}
