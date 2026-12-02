//! Each account's Gemini limits as last pieced together (see [`crate::gemini`]), kept in a file
//! so that a restart or an update does not forget the limit only Antigravity could tell.
//!
//! The file, `gemini-limits.json` in the app's data folder, holds for each saved account its
//! sign-in's email and its Gemini group in the shape of Google's quota summary. An entry is used
//! only for the account with the same name and email, so a different account saved later under an
//! old name starts afresh.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use kernel::json;
use serde_json::{Map, Value, json};

use crate::model::QuotaGroup;
use crate::parse;

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    email: Option<String>,
    group: QuotaGroup,
}

/// Each account's Gemini limits, by account name.
#[derive(Debug)]
pub struct GeminiMemory {
    file: Option<PathBuf>,
    entries: Mutex<BTreeMap<String, Entry>>,
}

impl GeminiMemory {
    /// The memory kept in `file`, starting with what it holds; `None` keeps it for this run only.
    #[must_use]
    pub fn new(file: Option<PathBuf>) -> Self {
        let entries = file.as_deref().map(load).unwrap_or_default();
        Self { file, entries: Mutex::new(entries) }
    }

    /// What is remembered for `account`, when it was the account with `email` (case-insensitive).
    #[must_use]
    pub fn get(&self, account: &str, email: Option<&str>) -> Option<QuotaGroup> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = entries.get(account)?;
        let same = match (entry.email.as_deref(), email) {
            (Some(known), Some(email)) => known.eq_ignore_ascii_case(email),
            (known, email) => known == email,
        };
        same.then(|| entry.group.clone())
    }

    /// Remembers `group` for `account` and its `email`, writing the file when anything changed.
    pub fn remember(&self, account: &str, email: Option<&str>, group: &QuotaGroup) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = Entry { email: email.map(str::to_owned), group: group.clone() };
        if entries.get(account) == Some(&entry) {
            return;
        }
        entries.insert(account.to_owned(), entry);
        if let Some(file) = &self.file {
            save(file, &entries);
        }
    }
}

fn load(file: &Path) -> BTreeMap<String, Entry> {
    let Ok(bytes) = std::fs::read(file) else { return BTreeMap::new() };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        tracing::warn!("the saved Gemini limits are unreadable; starting afresh");
        return BTreeMap::new();
    };
    let Some(Value::Object(accounts)) = json::get(&value, "accounts") else {
        return BTreeMap::new();
    };
    accounts
        .iter()
        .filter_map(|(account, entry)| {
            let group = parse::group(json::get(entry, "group")?);
            Some((account.clone(), Entry { email: json::text(entry, "email"), group }))
        })
        .collect()
}

/// Writes `entries` next to `file`, then moves it over the file.
fn save(file: &Path, entries: &BTreeMap<String, Entry>) {
    let accounts: Map<String, Value> = entries
        .iter()
        .map(|(account, entry)| {
            let saved = json!({ "email": entry.email, "group": parse::group_json(&entry.group) });
            (account.clone(), saved)
        })
        .collect();
    let text = format!("{:#}\n", json!({ "accounts": accounts }));
    let temporary = file.with_extension("json.tmp");
    let written = file
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&temporary, text))
        .and_then(|()| std::fs::rename(&temporary, file));
    if let Err(error) = written {
        tracing::warn!(%error, "the Gemini limits could not be saved");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::QuotaBucket;

    fn group(five_hour: f64) -> QuotaGroup {
        QuotaGroup {
            name: "Gemini Models".into(),
            description: "Gemini 4".into(),
            buckets: vec![
                QuotaBucket {
                    id: "gemini-5h".into(),
                    name: "Five Hour Limit Remaining".into(),
                    window: "5h".into(),
                    fraction: five_hour,
                    reset: Some("2026-12-02T18:49:47Z".parse().unwrap()),
                },
                QuotaBucket {
                    id: "gemini-weekly".into(),
                    name: "Weekly Limit Remaining".into(),
                    window: "weekly".into(),
                    fraction: 0.876,
                    reset: Some("2026-12-09T13:49:47Z".parse().unwrap()),
                },
            ],
        }
    }

    #[test]
    fn the_limits_outlive_the_run_that_learnt_them() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data").join("gemini-limits.json");
        let memory = GeminiMemory::new(Some(file.clone()));
        assert_eq!(memory.get("work", Some("work@example.com")), None);
        memory.remember("work", Some("Work@Example.com"), &group(0.52));
        memory.remember("home", None, &group(0.9));
        assert!(!file.with_extension("json.tmp").exists());

        let later = GeminiMemory::new(Some(file.clone()));
        assert_eq!(later.get("work", Some("work@example.com")), Some(group(0.52)));
        assert_eq!(later.get("home", None), Some(group(0.9)));
        let saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(saved["accounts"]["work"]["email"], "Work@Example.com");
        assert_eq!(saved["accounts"]["work"]["group"]["buckets"][0]["remainingFraction"], 0.52);
    }

    #[test]
    fn another_account_under_the_same_name_starts_afresh() {
        let memory = GeminiMemory::new(None);
        memory.remember("work", Some("old@example.com"), &group(0.3));
        assert_eq!(memory.get("work", Some("new@example.com")), None);
        assert_eq!(memory.get("work", None), None);
        assert_eq!(memory.get("other", Some("old@example.com")), None);
        memory.remember("home", None, &group(0.3));
        assert_eq!(memory.get("home", Some("someone@example.com")), None);
    }

    #[test]
    fn the_file_is_written_only_when_something_changed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gemini-limits.json");
        let memory = GeminiMemory::new(Some(file.clone()));
        memory.remember("work", Some("a@example.com"), &group(0.5));
        std::fs::remove_file(&file).unwrap();
        memory.remember("work", Some("a@example.com"), &group(0.5));
        assert!(!file.exists(), "nothing changed");
        memory.remember("work", Some("a@example.com"), &group(0.4));
        assert!(file.exists());
    }

    #[test]
    fn an_unreadable_or_unwritable_file_is_no_failure() {
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("broken.json");
        for text in ["{ not json", r#"{"accounts":[]}"#, r#"{"accounts":{"work":{"email":"a"}}}"#] {
            std::fs::write(&broken, text).unwrap();
            assert_eq!(GeminiMemory::new(Some(broken.clone())).get("work", Some("a")), None);
        }

        let blocker = dir.path().join("a file");
        std::fs::write(&blocker, "x").unwrap();
        let memory = GeminiMemory::new(Some(blocker.join("gemini-limits.json")));
        memory.remember("work", None, &group(0.5));
        assert_eq!(memory.get("work", None), Some(group(0.5)), "still remembered for this run");
    }
}
