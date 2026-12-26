//! A plan is a model-authored working note. Only the caller owns its lifetime.
use async_trait::async_trait;
use serde_json::{json, Value};

use crate::{Tool, ToolResult};

pub struct UpdatePlan;

#[async_trait]
impl Tool for UpdatePlan {
    fn name(&self) -> &str {
        "update_plan"
    }

    fn description(&self) -> &str {
        "Replace the current task checklist for a multi-step task. Send all steps each time, at most one in_progress. An empty plan clears it. This does not execute steps, assign work, or establish completion."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "plan": {
                    "type": "array",
                    "maxItems": 20,
                    "items": {
                        "type": "object",
                        "properties": {
                            "step": {"type": "string", "minLength": 1, "maxLength": 160},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]}
                        },
                        "required": ["step", "status"]
                    }
                }
            },
            "required": ["plan"]
        })
    }

    async fn execute(&self, input: Value) -> ToolResult {
        let Some(plan) = input
            .get("plan")
            .and_then(Value::as_array)
            .filter(|p| p.len() <= 20)
        else {
            return ToolResult::err("plan 必须为不超过 20 项的数组");
        };
        let mut lines = Vec::new();
        let mut active = false;
        for row in plan {
            let step = row["step"].as_str().unwrap_or_default().trim();
            if step.is_empty() || step.chars().count() > 160 || step.chars().any(char::is_control) {
                return ToolResult::err("step 需要 1 到 160 个字符的单行文字");
            }
            let mark = match row["status"].as_str() {
                Some("pending") => " ",
                Some("in_progress") if !active => {
                    active = true;
                    ">"
                }
                Some("in_progress") => return ToolResult::err("最多一项 in_progress"),
                Some("completed") => "x",
                _ => return ToolResult::err("status 必须为 pending、in_progress 或 completed"),
            };
            lines.push(format!("[{mark}] {step}"));
        }
        ToolResult::ok(if lines.is_empty() {
            "[]".to_string()
        } else {
            lines.join("\n")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn checklist_is_validated_as_a_whole() {
        let item = json!({"step":"校验文件","status":"in_progress"});
        let result = UpdatePlan
            .execute(json!({"plan":[item, {"step":"交付","status":"pending"}]}))
            .await;
        assert_eq!(result.content, "[>] 校验文件\n[ ] 交付");
        assert_eq!(UpdatePlan.execute(json!({"plan":[]})).await.content, "[]");
        for bad in [
            json!([item, item]),
            json!([{"step":"a\nb","status":"pending"}]),
            json!([{"step":"a"}]),
            json!(vec![item; 21]),
        ] {
            assert!(UpdatePlan.execute(json!({"plan":bad})).await.is_error);
        }
    }
}
