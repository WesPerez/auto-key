//! A single task library, independent of automatic-key profiles.
use super::TaskBook;
use anyhow::{Context, Result};

#[derive(serde::Serialize, serde::Deserialize, Default)]
#[serde(default)]
struct Document {
    #[serde(flatten)]
    book: TaskBook,
    pending_profiles: Vec<String>,
}
static PENDING: once_cell::sync::Lazy<parking_lot::RwLock<Vec<String>>> =
    once_cell::sync::Lazy::new(Default::default);
pub fn migration_note() -> String {
    let pending = PENDING.read();
    if pending.is_empty() {
        String::new()
    } else {
        format!(
            "部分旧配置暂未迁移：{}；原文件保留，修复后重启会重试",
            pending.join("、")
        )
    }
}
pub fn load() -> Result<TaskBook> {
    let path = crate::config::app_directory().join("tasks.json");
    let existed = path.try_exists()?;
    let mut doc: Document = if existed {
        serde_json::from_slice(&std::fs::read(&path)?)
            .with_context(|| format!("任务文件无法读取，原文件已保留：{}", path.display()))?
    } else {
        Document::default()
    };
    let names = if existed {
        std::mem::take(&mut doc.pending_profiles)
    } else {
        crate::config::list_config_names()?
    };
    let mut profiles = vec![(String::new(), doc.book)];
    let mut pending = Vec::new();
    for name in names {
        match crate::config::load_named_config(&name) {
            Ok(config) => profiles.push((name, config.workflow)),
            Err(error) => {
                crate::logging::log_error("task_migration", &error);
                pending.push(name);
            }
        }
    }
    let book = migrate(profiles);
    *PENDING.write() = pending;
    save(&book)?;
    Ok(book)
}
pub fn save(book: &TaskBook) -> Result<()> {
    crate::config::write_json_atomic(
        &crate::config::app_directory().join("tasks.json"),
        &Document {
            book: book.clone(),
            pending_profiles: PENDING.read().clone(),
        },
    )
}
fn migrate(profiles: Vec<(String, TaskBook)>) -> TaskBook {
    let mut result = TaskBook::default();
    for (profile, book) in profiles {
        for mut task in book.tasks {
            if result.tasks.contains(&task) {
                continue;
            }
            if result
                .tasks
                .iter()
                .any(|t| t.id == task.id || t.name == task.name)
            {
                task.name = format!("{} · {}", task.name, profile);
            }
            while task.id == 0 || result.tasks.iter().any(|t| t.id == task.id) {
                task.id = fastrand::u64(1..);
            }
            result.tasks.push(task);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migration_deduplicates_copies_and_preserves_changed_tasks() {
        let a = super::super::Task {
            id: 1,
            name: "任务".into(),
            ..Default::default()
        };
        let mut b = a.clone();
        b.repeat_count = 3;
        let migrated = migrate(vec![
            (
                "默认".into(),
                TaskBook {
                    tasks: vec![a.clone()],
                },
            ),
            ("第二套".into(), TaskBook { tasks: vec![a, b] }),
        ]);
        assert_eq!(migrated.tasks.len(), 2);
        assert_ne!(migrated.tasks[0].id, migrated.tasks[1].id);
        assert_eq!(migrated.tasks[1].repeat_count, 3);
        assert!(migrated.tasks[1].name.contains("第二套"));
    }
}
