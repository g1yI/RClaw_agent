//! 工作流可移植检查点。不包含主机路径、进程、授权、执行策略、回调目标或裁决。
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    pub label: String,
    pub generation: u32,
    pub snapshot_hash: String,
    pub args: serde_json::Value,
    pub effects: Vec<Effect>,
    #[serde(default)]
    pub replay: Vec<(u64, Replay)>,
    pub versions: Vec<(u32, String, Option<String>, bool)>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Effect {
    pub key: String,
    pub index: u32,
    pub op: String,
    pub write: bool,
    pub args_hash: String,
    pub status: String,
    pub result: Option<String>,
}

/// 只读取重放需要的字段，排除来源端启动配置和所有授权类事件。
#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Replay {
    RunStarted,
    RunResumed,
    Ask {
        actor: String,
        input_hash: String,
    },
    AskReplayed {
        actor: String,
        input_hash: String,
        answer: String,
        unresolved_disclosure: Option<String>,
    },
    Answer {
        ask_seq: u64,
        answer: String,
        unresolved_disclosure: Option<String>,
    },
}
