//! Core v2 Rust 核心：权限三档、硬拦截、审批、任务调度、看门狗、
//! 审计日志（第二阶段）+ 执行引擎与开机自启（第三阶段）+
//! 纯逻辑脑子（换脑子第一阶段：模型/对话/工具/记忆/MCP/搜索/换 key）。
//! 语音/接管/活动钩子已全迁 Rust（2026-12-16），Python 退役；
//! 文件/命令/截图/输入统一经 Rust 执行引擎，PowerShell 只作受控通道。

pub mod activity;
pub mod audit;
pub mod computer;
pub mod freefall;
pub mod voice;
pub mod brain;
pub mod autostart;
pub mod exec;
pub mod gate;
pub mod patch;
pub mod policy;
pub mod rules;
pub mod scheduler;
pub mod server;
pub mod watchdog;

// Each chat runs on its own worker thread. Only that worker's operations
// see its token; background tasks and other conversations stay independent.
thread_local! {
    static STOP: std::cell::OnceCell<std::sync::Arc<std::sync::atomic::AtomicBool>> = const { std::cell::OnceCell::new() };
}
pub fn bind_stop(flag:std::sync::Arc<std::sync::atomic::AtomicBool>) {
    STOP.with(|s| { let _=s.set(flag); });
}
pub fn stopped()->bool {
    STOP.with(|s| s.get().is_some_and(|flag|flag.load(std::sync::atomic::Ordering::Acquire)))
}

pub(crate) fn current_stop_flag() -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
    STOP.with(|s| s.get().cloned())
}
