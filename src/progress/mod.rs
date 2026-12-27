//! Show progress on interactive stderr while keeping stdout in selection order.
use anyhow::Result;
use serde::Serialize;
use std::io::{self, IsTerminal, Write};

pub fn counter(command: &str, json: bool) -> impl Fn(usize, usize) + '_ {
    let interactive = !json && io::stderr().is_terminal();
    move |done, total| {
        if interactive && total > 1 {
            let end = if done == total { "\n" } else { "" };
            let _ = write!(io::stderr(), "\r{command}: {done}/{total}{end}");
        }
    }
}

#[derive(Serialize)]
struct Row {
    id: String,
    ok: bool,
    output: String,
}

#[derive(Default)]
pub struct Report {
    rows: Vec<Row>,
}

impl Report {
    pub fn batch(mut completed: Vec<(usize, String, Result<String>)>) -> Self {
        completed.sort_unstable_by_key(|(index, ..)| *index);
        let rows = completed
            .into_iter()
            .map(|(_, id, result)| Row {
                id,
                ok: result.is_ok(),
                output: result.unwrap_or_else(|error| error.to_string()),
            })
            .collect();
        Self { rows }
    }

    pub fn record(&mut self, id: &str, ok: bool, output: impl Into<String>) {
        self.rows.push(Row {
            id: id.into(),
            ok,
            output: output.into(),
        });
    }

    pub fn check(&mut self, id: &str, mut issues: Vec<String>, result: Result<()>) {
        if let Err(error) = result {
            issues.push(format!("Error: {error}"));
        }
        if issues.is_empty() {
            self.record(id, true, "clean");
        } else {
            self.record(id, false, issues.join("; "));
        }
    }

    fn success(&self) -> bool {
        self.rows.iter().all(|row| row.ok)
    }

    pub fn render(&self, json: bool) -> Result<(String, bool)> {
        let output = if json {
            serde_json::to_string_pretty(&self.rows)?
        } else if self.rows.is_empty() {
            "No repositories".into()
        } else {
            self.rows
                .iter()
                .map(|row| {
                    let state = if row.ok { "OK" } else { "ERROR" };
                    format!("[{}] {state} {}", row.id, row.output)
                        .trim_end()
                        .to_owned()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        Ok((output, self.success()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_preserves_selection_order_and_json_whitespace() -> Result<()> {
        let report = Report::batch(vec![
            (1, "a".into(), Err(anyhow::anyhow!("failed"))),
            (0, "z".into(), Ok("line\n ".into())),
        ]);
        assert_eq!(
            report.render(false)?,
            ("[z] OK line\n[a] ERROR failed".into(), false)
        );
        let expected = r#"[
  {
    "id": "z",
    "ok": true,
    "output": "line\n "
  },
  {
    "id": "a",
    "ok": false,
    "output": "failed"
  }
]"#;
        assert_eq!(report.render(true)?, (expected.into(), false));
        Ok(())
    }

    #[test]
    fn doctor_keeps_findings_before_inspection_errors() -> Result<()> {
        let mut report = Report::default();
        report.check("ok", vec![], Ok(()));
        report.check(
            "bad",
            vec!["dirty".into()],
            Err(anyhow::anyhow!("invalid HEAD")),
        );
        assert_eq!(
            report.render(false)?,
            (
                "[ok] OK clean\n[bad] ERROR dirty; Error: invalid HEAD".into(),
                false
            )
        );
        Ok(())
    }

    #[test]
    fn empty_report_succeeds_in_both_formats() -> Result<()> {
        let report = Report::default();
        assert_eq!(report.render(true)?, ("[]".into(), true));
        assert_eq!(report.render(false)?, ("No repositories".into(), true));
        Ok(())
    }
}
