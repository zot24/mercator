//! Optional monthly snapshots. Only aggregates cross the provider boundary.
use crate::enrichment::{record_state, Enrichment, EnrichmentError, EnrichmentSummary};
use crate::project::Project;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub struct AiUsage(pub PathBuf);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    month: String,
    rows: Vec<Row>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Row {
    path: String,
    subscription: String,
    model: String,
    tokens: i64,
    cost_micros: Option<i64>,
}

pub fn month() -> String {
    chrono::Utc::now().format("%Y-%m").to_string()
}

impl Enrichment for AiUsage {
    fn name(&self) -> &'static str {
        "AI usage"
    }

    fn applies_to(&self, p: &Project) -> bool {
        !p.path.is_empty()
    }

    async fn run(
        &self,
        db_path: &Path,
        projects: &[Project],
    ) -> Result<EnrichmentSummary, EnrichmentError> {
        let mut conn = crate::db::open(db_path).map_err(EnrichmentError::Config)?;
        let result = self.import(&mut conn, projects);
        record_state(
            &conn,
            self.name(),
            "all",
            result.is_ok(),
            result.as_ref().err().map(String::as_str),
        )
        .map_err(EnrichmentError::Config)?;
        result.map_err(EnrichmentError::Parse)
    }
}

impl AiUsage {
    fn import(
        &self,
        conn: &mut Connection,
        projects: &[Project],
    ) -> Result<EnrichmentSummary, String> {
        let file = std::fs::File::open(&self.0).map_err(|e| e.to_string())?;
        // Do not echo potentially sensitive source values into provider errors.
        let snapshot: Snapshot =
            serde_json::from_reader(std::io::BufReader::new(file)).map_err(|e| {
                format!(
                    "invalid snapshot at line {}, column {}",
                    e.line(),
                    e.column()
                )
            })?;
        if snapshot.month != month() {
            return Err("expected current UTC month (YYYY-MM)".into());
        }
        let known: HashSet<_> = projects
            .iter()
            .filter(|p| self.applies_to(p))
            .map(|p| &p.path)
            .collect();
        let mut touched = HashSet::new();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM ai_usage", [])
            .map_err(|e| e.to_string())?;
        // Keep both totals exactly representable when the browser sums the groups.
        let mut tokens = 0;
        let mut cost = 0;
        for (i, row) in snapshot.rows.iter().enumerate() {
            if !known.contains(&row.path) {
                return Err(format!("unknown project at row {}", i + 1));
            }
            let micros = row.cost_micros.unwrap_or_default();
            const MAX: i64 = (1 << 53) - 1;
            if row.model.trim().is_empty()
                || row.subscription.trim().is_empty()
                || !(0..=MAX - tokens).contains(&row.tokens)
                || !(0..=MAX - cost).contains(&micros)
            {
                return Err(format!("invalid group or amount at row {}", i + 1));
            }
            tokens += row.tokens;
            cost += micros;
            touched.insert(&row.path);
            tx.execute(
                "INSERT INTO ai_usage (project_id, month, subscription, model, tokens, cost_micros)
                 VALUES ((SELECT id FROM projects WHERE path=?1), ?2, ?3, ?4, ?5, ?6)",
                params![
                    row.path,
                    snapshot.month,
                    row.subscription,
                    row.model,
                    row.tokens,
                    row.cost_micros
                ],
            )
            .map_err(|e| format!("row {}: {e}", i + 1))?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        let mut summary = EnrichmentSummary::new(self.name());
        summary.projects_touched = touched.len();
        summary.records_upserted = snapshot.rows.len();
        Ok(summary)
    }
}

pub fn list(conn: &Connection, month: &str) -> rusqlite::Result<Vec<Row>> {
    let mut stmt = conn.prepare(
        "SELECT p.path, a.subscription, a.model, a.tokens, a.cost_micros
        FROM ai_usage a JOIN projects p ON p.id=a.project_id WHERE a.month=?1
        ORDER BY p.path, a.subscription, a.model",
    )?;
    let rows = stmt.query_map([month], |r| {
        Ok(Row {
            path: r.get(0)?,
            subscription: r.get(1)?,
            model: r.get(2)?,
            tokens: r.get(3)?,
            cost_micros: r.get(4)?,
        })
    })?;
    rows.collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use serde_json::json;

    #[tokio::test]
    async fn snapshot_replaces_groups_atomically_and_expires() {
        let temp = tempfile::tempdir().unwrap();
        let source = AiUsage(temp.path().join("usage.json"));
        let path = temp.path().join("map.db");
        let mut conn = db::open(&path).unwrap();
        for project in ["/a/demo", "/b/demo"] {
            conn.execute("INSERT INTO projects (path,name,description,project_type) VALUES (?,'demo','','Folder')",[project]).unwrap();
        }
        let projects = db::load_all_projects(&conn).unwrap();
        let a = json!({"path":"/a/demo","model":"mini","subscription":"team","tokens":80,"costMicros":0});
        let b = json!({"path":"/b/demo","model":"mini","subscription":"team","tokens":42});
        let write = |rows| {
            std::fs::write(&source.0, json!({"month":month(),"rows":rows}).to_string()).unwrap()
        };
        write(json!([a, b]));
        for _ in 0..2 {
            let summary = source.run(&path, &projects).await.unwrap();
            assert_eq!(summary.projects_touched, 2);
            let rows = list(&conn, &month()).unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].cost_micros, Some(0));
            assert_eq!(rows[1].cost_micros, None);
        }
        assert!(list(&conn, "2001-02").unwrap().is_empty());
        for (field, value) in [
            ("tokens", json!(-1)),
            ("costMicros", json!(1u64 << 53)),
            ("path", json!("/other")),
            ("prompt", json!("secret")),
        ] {
            let mut bad = b.clone();
            bad[field] = value;
            write(json!([bad]));
            assert!(source.run(&path, &projects).await.is_err());
        }
        write(json!([a, a]));
        assert!(source.run(&path, &projects).await.is_err());
        assert_eq!(list(&conn, &month()).unwrap().len(), 2);
        write(json!([b]));
        source.run(&path, &projects).await.unwrap();
        assert_eq!(list(&conn, &month()).unwrap().len(), 1);
        db::purge_project(&mut conn, "/b/demo").unwrap();
        assert!(list(&conn, &month()).unwrap().is_empty());
    }
}
