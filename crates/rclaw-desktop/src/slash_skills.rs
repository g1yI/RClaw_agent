//! 补全与 /skills 使用同一份技能索引。管理面板的 skills_list 只含可归档的顶层技能。
use std::path::Path;

use serde::Serialize;
use tauri::State;

use crate::state::AppState;

#[derive(Serialize)]
pub struct SlashSkill {
    name: String,
    title: String,
    description: String,
    path: String,
}

fn entries(dir: &Path) -> Vec<SlashSkill> {
    let Ok(root) = dir.canonicalize() else {
        return Vec::new();
    };
    let prefix = format!("{}/", dir.to_string_lossy().replace('\\', "/"));
    rclaw_store::skills::build_summaries_in(dir)
        .into_iter()
        .filter_map(|skill| {
            let path = skill.path.strip_prefix(&prefix)?;
            // 不把归档、隐藏目录和经链接重定向的文件作为技能入口推荐。
            if path.split('/').any(|part| part.starts_with('.')) || path.contains(char::is_control)
            {
                return None;
            }
            let file = root.join(path);
            if file.canonicalize().ok()? != file {
                return None;
            }
            let rel = Path::new(path);
            let name = if path.ends_with("/SKILL.md") {
                rel.parent()?.file_name()?
            } else {
                rel.file_stem()?
            };
            Some(SlashSkill {
                name: name.to_str()?.to_string(),
                title: skill.title,
                description: skill.description,
                path: path.to_string(),
            })
        })
        .collect()
}

#[tauri::command]
pub async fn slash_skills(state: State<'_, AppState>) -> Result<Vec<SlashSkill>, String> {
    let dir = state.layout().ok_or("agent 尚未启动")?.skills_dir;
    tauri::async_runtime::spawn_blocking(move || entries(&dir))
        .await
        .map_err(|e| format!("读取技能索引失败: {e}"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn lists_flat_top_level_and_nested_skills_without_archives() {
        let temp = tempfile::tempdir().unwrap();
        let paths = [
            "one.md",
            "two/SKILL.md",
            "pkg/skills/two/SKILL.md",
            "pkg/skills/three.md",
        ];
        for path in paths.into_iter().chain([".archive/skills/old.md"]) {
            let file = temp.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "# 标题\n\n简述").unwrap();
        }
        let skills = super::entries(temp.path());
        assert_eq!(skills.len(), paths.len());
        for (path, name) in paths.into_iter().zip(["one", "two", "two", "three"]) {
            let skill = skills.iter().find(|s| s.path == path).unwrap();
            assert_eq!(skill.name, name);
            assert_eq!(skill.title, "标题");
            assert_eq!(skill.description, "简述");
        }
    }
}
