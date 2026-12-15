//! Core v2 第二阶段 Rust 核心：权限三档、硬拦截、审批、任务调度、
//! 看门狗、审计日志。Python 只留模型调用/MCP/记忆/语音/工具执行桥，
//! 执行前必须经本核心门控服务决策；Python policy 保留为第二道。

pub mod audit;
pub mod gate;
pub mod policy;
pub mod rules;
pub mod scheduler;
pub mod server;
pub mod watchdog;
