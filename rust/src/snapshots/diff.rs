use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::Value;

use super::{Row, SecretStore, SnapshotError, history::Metadata};

#[derive(Serialize)]
pub(super) struct SnapshotDiff {
    config_a: Metadata,
    config_b: Metadata,
    diff_lines: Vec<String>,
    identical: bool,
}

impl SecretStore {
    pub(super) async fn config_diff(
        &self,
        ip: &str,
        a: i64,
        b: i64,
    ) -> Result<Option<SnapshotDiff>, SnapshotError> {
        let slot = self.slot_readers.read().await;
        let mut tx = self.database.begin().await?;
        let mut rows: Vec<Row> = sqlx::query_as(
            "SELECT s.* FROM config_snapshots AS s JOIN devices AS d ON d.id = s.device_id
             WHERE d.ip = ? AND s.id IN (?, ?) ORDER BY s.id",
        )
        .bind(ip)
        .bind(a.min(b))
        .bind(a.max(b))
        .fetch_all(&mut *tx)
        .await?;
        let Some(last) = rows.pop() else {
            return Ok(None);
        };
        let first = rows.pop();
        let (row_a, row_b) = match first.as_ref() {
            Some(first) if first.id == a => (first, &last),
            Some(first) => (&last, first),
            None if a == b => (&last, &last),
            None => return Ok(None),
        };
        let (generation, keys) = self.verified_keyring(&mut tx).await?;
        tx.commit().await?;
        drop(slot);
        let left = row_a.decrypt(generation, &keys)?;
        let right = row_b.decrypt(generation, &keys)?;
        let mut diff_lines = Vec::new();
        compare("", Some(&left.config), Some(&right.config), &mut diff_lines);
        for path in left
            .tags
            .keys()
            .chain(right.tags.keys())
            .collect::<BTreeSet<_>>()
        {
            if left.tags.get(path) != right.tags.get(path) {
                diff_lines.push(format!("~ {path}: secret changed"));
            }
        }
        Ok(Some(SnapshotDiff {
            config_a: row_a.into(),
            config_b: row_b.into(),
            identical: diff_lines.is_empty(),
            diff_lines,
        }))
    }
}

fn compare(path: &str, a: Option<&Value>, b: Option<&Value>, lines: &mut Vec<String>) {
    if a == b {
        return;
    }
    match (a, b) {
        (Some(Value::Object(a)), Some(Value::Object(b))) => {
            for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
                let segment = key.replace('~', "~0").replace('/', "~1");
                compare(&format!("{path}/{segment}"), a.get(key), b.get(key), lines);
            }
        }
        (Some(Value::Array(a)), Some(Value::Array(b))) => {
            for index in 0..a.len().max(b.len()) {
                compare(
                    &format!("{path}/{index}"),
                    a.get(index),
                    b.get(index),
                    lines,
                );
            }
        }
        _ => {
            if let Some(a) = a {
                lines.push(format!("- {path}: {a}"));
            }
            if let Some(b) = b {
                lines.push(format!("+ {path}: {b}"));
            }
        }
    }
}
