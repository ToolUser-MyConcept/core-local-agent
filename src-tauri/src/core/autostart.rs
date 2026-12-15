//! Windows 开机自启（当前用户）：只维护 HKCU Run 下的单一值名。
//!
//! 该功能用于程序自身设置，不经过模型门控；注册表路径和值名固定，
//! 不接受外部传入，避免被用作任意注册表写入通道。

use std::path::Path;

#[cfg(windows)]
use std::process::{Command, Output};

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "CoreLocalAgent";

/// 查询当前用户是否已启用 CoreLocalAgent 开机自启。
pub fn autostart_enabled() -> bool {
    #[cfg(not(windows))]
    {
        false
    }

    #[cfg(windows)]
    {
        let args = build_query_args();
        match run_reg(&args) {
            Ok(output) => output.status.success(),
            Err(_) => false,
        }
    }
}

/// 设置或取消当前用户的 CoreLocalAgent 开机自启，返回设置后的实际状态。
pub fn set_autostart(on: bool) -> Result<bool, String> {
    #[cfg(not(windows))]
    {
        let _ = on;
        Err("开机自启仅支持 Windows".into())
    }

    #[cfg(windows)]
    {
        if on {
            let exe =
                std::env::current_exe().map_err(|err| format!("读取当前程序路径失败: {err}"))?;
            let quoted = quote_exe_path(&exe);
            let args = build_add_args(&quoted);
            let output = run_reg(&args)?;
            if !output.status.success() {
                return Err(reg_error("写入开机自启", &output));
            }
            Ok(autostart_enabled())
        } else {
            let args = build_delete_args();
            let output = run_reg(&args)?;
            if !output.status.success() && autostart_enabled() {
                return Err(reg_error("删除开机自启", &output));
            }
            Ok(autostart_enabled())
        }
    }
}

fn quote_exe_path(path: &Path) -> String {
    quote_path_str(&path.to_string_lossy())
}

fn quote_path_str(path: &str) -> String {
    format!("\"{path}\"")
}

fn build_query_args() -> Vec<String> {
    vec![
        "query".into(),
        RUN_KEY.into(),
        "/v".into(),
        VALUE_NAME.into(),
    ]
}

fn build_add_args(quoted_exe: &str) -> Vec<String> {
    vec![
        "add".into(),
        RUN_KEY.into(),
        "/v".into(),
        VALUE_NAME.into(),
        "/t".into(),
        "REG_SZ".into(),
        "/d".into(),
        quoted_exe.to_string(),
        "/f".into(),
    ]
}

fn build_delete_args() -> Vec<String> {
    vec![
        "delete".into(),
        RUN_KEY.into(),
        "/v".into(),
        VALUE_NAME.into(),
        "/f".into(),
    ]
}

#[cfg(windows)]
fn run_reg(args: &[String]) -> Result<Output, String> {
    let mut cmd = Command::new("reg.exe");
    cmd.args(args);
    configure_no_window(&mut cmd);
    cmd.output()
        .map_err(|err| format!("启动 reg.exe 失败: {err}"))
}

#[cfg(windows)]
fn configure_no_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(windows)]
fn reg_error(action: &str, output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if !stderr.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    let code = output
        .status
        .code()
        .map(|value| value.to_string())
        .unwrap_or_else(|| "未知".into());
    if detail.is_empty() {
        format!("{action}失败（退出码 {code}）")
    } else {
        format!("{action}失败（退出码 {code}）: {detail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_key_and_value_name_are_fixed() {
        assert_eq!(
            RUN_KEY,
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run"
        );
        assert_eq!(VALUE_NAME, "CoreLocalAgent");
    }

    #[test]
    fn exe_path_is_wrapped_in_quotes() {
        assert_eq!(
            quote_path_str(r"C:\Program Files\Core\core.exe"),
            r#""C:\Program Files\Core\core.exe""#
        );
        assert_eq!(
            quote_exe_path(Path::new(r"D:\core-v2\agent.exe")),
            r#""D:\core-v2\agent.exe""#
        );
    }

    #[test]
    fn reg_args_only_touch_single_value() {
        let quoted = quote_path_str(r"C:\Program Files\Core\core.exe");
        let query = build_query_args();
        assert_eq!(
            query,
            vec![
                "query".to_string(),
                RUN_KEY.to_string(),
                "/v".to_string(),
                VALUE_NAME.to_string()
            ]
        );

        let add = build_add_args(&quoted);
        assert_eq!(
            add,
            vec![
                "add".to_string(),
                RUN_KEY.to_string(),
                "/v".to_string(),
                VALUE_NAME.to_string(),
                "/t".to_string(),
                "REG_SZ".to_string(),
                "/d".to_string(),
                quoted,
                "/f".to_string()
            ]
        );

        let delete = build_delete_args();
        assert_eq!(
            delete,
            vec![
                "delete".to_string(),
                RUN_KEY.to_string(),
                "/v".to_string(),
                VALUE_NAME.to_string(),
                "/f".to_string()
            ]
        );
    }
}
