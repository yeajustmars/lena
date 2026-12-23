// lena-core/src/report.rs

//! Enriched Multi-Format Indexing Report Engine (`log`, `json`, `ndjson`, `edn`, `markdown`, `xml`).

use std::{
    collections::HashMap,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::config::ReportConfig;

fn default_report_mode() -> String {
    "incremental".to_string()
}

/// Execution outcome for an individual language adapter during `lena index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AdapterRunStatus {
    #[default]
    Success,
    SkippedUnchanged,
    PartialFailure,
    Failed,
    NotFound,
}

impl AdapterRunStatus {
    /// Returns the canonical snake_case wire/display identifier for this status.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::SkippedUnchanged => "skipped_unchanged",
            Self::PartialFailure => "partial_failure",
            Self::Failed => "failed",
            Self::NotFound => "not_found",
        }
    }
}

/// Structured sidecar diagnostic captured from an adapter's `@DIAG:` stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub level: String,
    pub file: String,
    pub line: i64,
    pub col: i64,
    pub symbol: String,
    pub category: String,
    pub message: String,
    pub adapter: String,
}

/// Per-adapter telemetry summary recorded during an indexing run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AdapterSummary {
    pub status: AdapterRunStatus,
    pub exit_code: Option<i32>,
    pub total_facts: usize,
    pub files_discovered: usize,
    pub files_parsed: usize,
    pub files_skipped: usize,
    pub files_failed: usize,
    pub bytes_processed: u64,
    pub duration_ms: u64,
    pub discover_ms: u64,
    pub parse_ms: u64,
    pub emit_ms: u64,
    pub ingest_ms: u64,
    pub diagnostic_count: usize,
    pub error_count: usize,
    pub warn_count: usize,
    pub info_count: usize,
    pub ingest_parse_errors: usize,
    pub ingest_validation_errors: usize,
    pub ingest_failed_chunks: usize,
}

/// Complete indexing run report persisted to `<project_root>/.lena/reports/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct IndexingReport {
    pub timestamp: String,
    pub target_dir: String,
    #[serde(default = "default_report_mode")]
    pub mode: String,
    pub total_duration_ms: u64,
    pub total_facts_ingested: usize,
    pub files_discovered: usize,
    pub files_indexed: usize,
    pub files_skipped_unchanged: usize,
    pub files_deleted_cleaned: usize,
    pub symbols_promoted: usize,
    pub adapter_summaries: HashMap<String, AdapterSummary>,
    pub diagnostics: Vec<Diagnostic>,
}

impl IndexingReport {
    #[must_use]
    pub fn new(target: &Path) -> Self {
        Self {
            timestamp: chrono::Utc::now().to_rfc3339(),
            target_dir: target.to_string_lossy().to_string(),
            mode: default_report_mode(),
            ..Default::default()
        }
    }

    #[must_use]
    pub fn with_mode(mut self, mode: impl Into<String>) -> Self {
        self.mode = mode.into();
        self
    }

    /// Records a sidecar diagnostic and updates per-adapter severity counters.
    pub fn record_diagnostic(&mut self, diag: Diagnostic) {
        let summary = self
            .adapter_summaries
            .entry(diag.adapter.clone())
            .or_default();
        summary.diagnostic_count += 1;
        match diag.level.to_ascii_lowercase().as_str() {
            "error" | "err" => summary.error_count += 1,
            "warn" | "warning" => summary.warn_count += 1,
            "info" => summary.info_count += 1,
            _ => {}
        }
        self.diagnostics.push(diag);
    }

    /// Backward-compatible helper recording a basic successful adapter completion.
    pub fn record_adapter_success(&mut self, adapter: &str, facts: usize, duration: Duration) {
        let summary = self
            .adapter_summaries
            .entry(adapter.to_string())
            .or_default();
        summary.status = AdapterRunStatus::Success;
        if summary.exit_code.is_none() {
            summary.exit_code = Some(0);
        }
        summary.total_facts += facts;
        summary.duration_ms += u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    }

    /// Records a full [`AdapterSummary`], preserving any diagnostic counters already accumulated
    /// asynchronously via [`Self::record_diagnostic`].
    pub fn record_adapter_summary(&mut self, adapter: &str, mut incoming: AdapterSummary) {
        if let Some(existing) = self.adapter_summaries.get(adapter) {
            incoming.diagnostic_count = incoming.diagnostic_count.max(existing.diagnostic_count);
            incoming.error_count = incoming.error_count.max(existing.error_count);
            incoming.warn_count = incoming.warn_count.max(existing.warn_count);
            incoming.info_count = incoming.info_count.max(existing.info_count);
        }
        self.adapter_summaries.insert(adapter.to_string(), incoming);
    }

    /// Returns `true` when `--strict` mode should exit non-zero due to adapter failures, failed
    /// files, error-level diagnostics, or ingestion parse/validation/transaction errors.
    #[must_use]
    pub fn has_strict_failures(&self) -> bool {
        self.adapter_summaries.values().any(|s| {
            matches!(
                s.status,
                AdapterRunStatus::PartialFailure
                    | AdapterRunStatus::Failed
                    | AdapterRunStatus::NotFound
            ) || s.exit_code.is_some_and(|code| code != 0)
                || s.files_failed > 0
                || s.error_count > 0
                || s.ingest_parse_errors > 0
                || s.ingest_validation_errors > 0
                || s.ingest_failed_chunks > 0
        })
    }

    /// Writes the formatted indexing report to `<project_root>/<config.output_dir>/index-<ts>.<ext>`.
    ///
    /// # Errors
    /// Returns an error if creating the report directory or writing the report file fails.
    pub fn write_to_disk(
        &self,
        config: &ReportConfig,
        project_root: &Path,
    ) -> anyhow::Result<PathBuf> {
        if !config.enabled {
            return Ok(PathBuf::new());
        }

        let out_dir = project_root.join(&config.output_dir);
        fs::create_dir_all(&out_dir)?;

        let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
        let ext = match config.format.to_lowercase().as_str() {
            "json" | "ndjson" => "json",
            "edn" | "ndedn" => "edn",
            "markdown" => "md",
            "xml" => "xml",
            _ => "log",
        };

        let file_path = out_dir.join(format!("index-{ts}.{ext}"));
        let content = self.format_report(&config.format);
        fs::write(&file_path, content)?;

        Ok(file_path)
    }

    fn sorted_adapters(&self) -> Vec<(&String, &AdapterSummary)> {
        let mut entries: Vec<(&String, &AdapterSummary)> = self.adapter_summaries.iter().collect();
        entries.sort_by_key(|(a, _)| *a);
        entries
    }

    /// Formats this report in one of the 6 supported output formats:
    /// `json`, `ndjson`, `edn` (or `ndedn`), `markdown`, `xml`, or `log` (default).
    #[must_use]
    pub fn format_report(&self, format: &str) -> String {
        let mode = if self.mode.is_empty() {
            "incremental"
        } else {
            self.mode.as_str()
        };

        match format.to_lowercase().as_str() {
            "json" => serde_json::to_string_pretty(self).unwrap_or_default(),
            "ndjson" => {
                let mut out = String::new();
                let meta = serde_json::json!({
                    "meta": {
                        "timestamp": self.timestamp,
                        "target_dir": self.target_dir,
                        "mode": mode,
                        "total_duration_ms": self.total_duration_ms,
                        "total_facts_ingested": self.total_facts_ingested,
                        "files_discovered": self.files_discovered,
                        "files_indexed": self.files_indexed,
                        "files_skipped_unchanged": self.files_skipped_unchanged,
                        "files_deleted_cleaned": self.files_deleted_cleaned,
                        "symbols_promoted": self.symbols_promoted,
                        "adapter_summaries": self.adapter_summaries,
                    }
                });
                out.push_str(&serde_json::to_string(&meta).unwrap_or_default());
                out.push('\n');
                for diag in &self.diagnostics {
                    out.push_str(&serde_json::to_string(diag).unwrap_or_default());
                    out.push('\n');
                }
                out
            }
            "edn" | "ndedn" => {
                let mut out = format!(
                    "{{:timestamp \"{}\" :target-dir \"{}\" :mode :{} :total-duration-ms {} :total-facts {} :files-discovered {} :files-indexed {} :files-skipped-unchanged {} :files-deleted-cleaned {} :symbols-promoted {} :adapters {{",
                    escape_edn(&self.timestamp),
                    escape_edn(&self.target_dir),
                    sanitize_edn_keyword(mode),
                    self.total_duration_ms,
                    self.total_facts_ingested,
                    self.files_discovered,
                    self.files_indexed,
                    self.files_skipped_unchanged,
                    self.files_deleted_cleaned,
                    self.symbols_promoted,
                );

                for (adapter, summary) in self.sorted_adapters() {
                    let exit_edn = summary
                        .exit_code
                        .map_or_else(|| "nil".to_string(), |c| c.to_string());
                    let _ = write!(
                        out,
                        ":{} {{:status :{} :exit-code {} :facts {} :files-discovered {} :files-parsed {} :files-skipped {} :files-failed {} :bytes-processed {} :duration-ms {} :discover-ms {} :parse-ms {} :emit-ms {} :ingest-ms {} :diagnostics {} :errors {} :warnings {} :infos {} :ingest-parse-errors {} :ingest-validation-errors {} :ingest-failed-chunks {}}} ",
                        sanitize_edn_keyword(adapter),
                        summary.status.as_str(),
                        exit_edn,
                        summary.total_facts,
                        summary.files_discovered,
                        summary.files_parsed,
                        summary.files_skipped,
                        summary.files_failed,
                        summary.bytes_processed,
                        summary.duration_ms,
                        summary.discover_ms,
                        summary.parse_ms,
                        summary.emit_ms,
                        summary.ingest_ms,
                        summary.diagnostic_count,
                        summary.error_count,
                        summary.warn_count,
                        summary.info_count,
                        summary.ingest_parse_errors,
                        summary.ingest_validation_errors,
                        summary.ingest_failed_chunks,
                    );
                }
                out.push_str("}\n:diagnostics [\n");

                for diag in &self.diagnostics {
                    let _ = writeln!(
                        out,
                        "  {{:adapter \"{}\" :level :{} :file \"{}\" :line {} :col {} :symbol \"{}\" :category :{} :message \"{}\"}}",
                        escape_edn(&diag.adapter),
                        sanitize_edn_keyword(&diag.level.to_lowercase()),
                        escape_edn(&diag.file),
                        diag.line,
                        diag.col,
                        escape_edn(&diag.symbol),
                        sanitize_edn_keyword(&diag.category),
                        escape_edn(&diag.message),
                    );
                }
                out.push_str("]}\n");
                out
            }
            "markdown" => {
                let mut out = format!(
                    "# Leña Indexing Report\n\n**Target:** `{}`  \n**Mode:** `{}`  \n**Timestamp:** `{}`  \n**Total Time:** `{}ms`  \n**Total Facts:** `{}`  \n**Files (discovered / indexed / skipped / deleted):** `{} / {} / {} / {}`  \n**Symbols Promoted:** `{}`\n\n## Adapter Summary\n\n| Adapter | Status | Exit | Files (ok/skip/fail/disc) | Bytes | Facts | Timing (disc/parse/emit/ing/wall ms) | Diags (E/W/I) | Ingest Errs (P/V/C) |\n|---|---|---|---|---|---|---|---|---|\n",
                    self.target_dir,
                    mode,
                    self.timestamp,
                    self.total_duration_ms,
                    self.total_facts_ingested,
                    self.files_discovered,
                    self.files_indexed,
                    self.files_skipped_unchanged,
                    self.files_deleted_cleaned,
                    self.symbols_promoted,
                );

                for (adapter, summary) in self.sorted_adapters() {
                    let exit_str = summary
                        .exit_code
                        .map_or_else(|| "-".to_string(), |c| c.to_string());
                    let _ = writeln!(
                        out,
                        "| {} | {} | {} | {}/{}/{}/{} | {} | {} | {}/{}/{}/{}/{} | {}/{}/{} ({}) | {}/{}/{} |",
                        adapter,
                        summary.status.as_str(),
                        exit_str,
                        summary.files_parsed,
                        summary.files_skipped,
                        summary.files_failed,
                        summary.files_discovered,
                        summary.bytes_processed,
                        summary.total_facts,
                        summary.discover_ms,
                        summary.parse_ms,
                        summary.emit_ms,
                        summary.ingest_ms,
                        summary.duration_ms,
                        summary.error_count,
                        summary.warn_count,
                        summary.info_count,
                        summary.diagnostic_count,
                        summary.ingest_parse_errors,
                        summary.ingest_validation_errors,
                        summary.ingest_failed_chunks,
                    );
                }

                out.push_str("\n## Diagnostics\n\n");
                for diag in &self.diagnostics {
                    let _ = writeln!(
                        out,
                        "* **{}** `[{}]` in `{}:{}:{}` ({}): {}",
                        diag.level.to_uppercase(),
                        diag.adapter,
                        diag.file,
                        diag.line,
                        diag.col,
                        diag.symbol,
                        diag.message,
                    );
                }
                out
            }
            "xml" => {
                let mut out = format!(
                    "<indexing-report>\n  <meta target=\"{}\" mode=\"{}\" timestamp=\"{}\" duration-ms=\"{}\" facts=\"{}\" files-discovered=\"{}\" files-indexed=\"{}\" files-skipped-unchanged=\"{}\" files-deleted-cleaned=\"{}\" symbols-promoted=\"{}\"/>\n  <adapters>\n",
                    escape_xml(&self.target_dir),
                    escape_xml(mode),
                    escape_xml(&self.timestamp),
                    self.total_duration_ms,
                    self.total_facts_ingested,
                    self.files_discovered,
                    self.files_indexed,
                    self.files_skipped_unchanged,
                    self.files_deleted_cleaned,
                    self.symbols_promoted,
                );

                for (adapter, summary) in self.sorted_adapters() {
                    let exit_attr = summary
                        .exit_code
                        .map_or_else(String::new, |c| format!(" exit-code=\"{c}\""));
                    let _ = writeln!(
                        out,
                        "    <adapter name=\"{}\" status=\"{}\"{exit_attr} facts=\"{}\" files-discovered=\"{}\" files-parsed=\"{}\" files-skipped=\"{}\" files-failed=\"{}\" bytes-processed=\"{}\" duration-ms=\"{}\" discover-ms=\"{}\" parse-ms=\"{}\" emit-ms=\"{}\" ingest-ms=\"{}\" diagnostics=\"{}\" errors=\"{}\" warnings=\"{}\" infos=\"{}\" ingest-parse-errors=\"{}\" ingest-validation-errors=\"{}\" ingest-failed-chunks=\"{}\"/>",
                        escape_xml(adapter),
                        summary.status.as_str(),
                        summary.total_facts,
                        summary.files_discovered,
                        summary.files_parsed,
                        summary.files_skipped,
                        summary.files_failed,
                        summary.bytes_processed,
                        summary.duration_ms,
                        summary.discover_ms,
                        summary.parse_ms,
                        summary.emit_ms,
                        summary.ingest_ms,
                        summary.diagnostic_count,
                        summary.error_count,
                        summary.warn_count,
                        summary.info_count,
                        summary.ingest_parse_errors,
                        summary.ingest_validation_errors,
                        summary.ingest_failed_chunks,
                    );
                }
                out.push_str("  </adapters>\n  <diagnostics>\n");

                for diag in &self.diagnostics {
                    let _ = writeln!(
                        out,
                        "    <diagnostic level=\"{}\" adapter=\"{}\" file=\"{}\" line=\"{}\" col=\"{}\" symbol=\"{}\" category=\"{}\">{}</diagnostic>",
                        escape_xml(&diag.level),
                        escape_xml(&diag.adapter),
                        escape_xml(&diag.file),
                        diag.line,
                        diag.col,
                        escape_xml(&diag.symbol),
                        escape_xml(&diag.category),
                        escape_xml(&diag.message),
                    );
                }
                out.push_str("  </diagnostics>\n</indexing-report>\n");
                out
            }
            _ => {
                let mut out = format!(
                    "LEÑA INDEXING REPORT\nTarget: {}\nMode: {}\nTimestamp: {}\nDuration: {}ms\nFacts: {}\nFiles: discovered={} indexed={} skipped_unchanged={} deleted_cleaned={}\nSymbols Promoted: {}\n\nADAPTERS:\n",
                    self.target_dir,
                    mode,
                    self.timestamp,
                    self.total_duration_ms,
                    self.total_facts_ingested,
                    self.files_discovered,
                    self.files_indexed,
                    self.files_skipped_unchanged,
                    self.files_deleted_cleaned,
                    self.symbols_promoted,
                );

                for (adapter, summary) in self.sorted_adapters() {
                    let exit_str = summary
                        .exit_code
                        .map_or_else(|| "-".to_string(), |c| c.to_string());
                    let _ = writeln!(
                        out,
                        "  [{}] Status: {} (exit: {}) | Files: ok={} skip={} fail={}/{} | Bytes: {} | Facts: {} | Duration: {}ms (disc={}ms parse={}ms emit={}ms ingest={}ms) | Diagnostics: {} (E:{} W:{} I:{}) | Ingest Errors: parse={} val={} chunks={}",
                        adapter,
                        summary.status.as_str(),
                        exit_str,
                        summary.files_parsed,
                        summary.files_skipped,
                        summary.files_failed,
                        summary.files_discovered,
                        summary.bytes_processed,
                        summary.total_facts,
                        summary.duration_ms,
                        summary.discover_ms,
                        summary.parse_ms,
                        summary.emit_ms,
                        summary.ingest_ms,
                        summary.diagnostic_count,
                        summary.error_count,
                        summary.warn_count,
                        summary.info_count,
                        summary.ingest_parse_errors,
                        summary.ingest_validation_errors,
                        summary.ingest_failed_chunks,
                    );
                }

                out.push_str("\nDIAGNOSTICS:\n");
                for diag in &self.diagnostics {
                    let _ = writeln!(
                        out,
                        "[{}] {} {}:{}:{} ({}): {} - {}",
                        diag.adapter,
                        diag.level.to_uppercase(),
                        diag.file,
                        diag.line,
                        diag.col,
                        diag.symbol,
                        diag.category,
                        diag.message,
                    );
                }
                out
            }
        }
    }
}

fn escape_edn(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out
}

fn sanitize_edn_keyword(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches(':');
    if trimmed.is_empty() {
        return "unknown".to_string();
    }
    trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_legacy_v1_report_json_backward_deserialization() {
        let legacy_json = r#"{
            "timestamp": "2026-01-01T00:00:00Z",
            "target_dir": ".",
            "total_duration_ms": 120,
            "total_facts_ingested": 450,
            "adapter_summaries": {
                "rust": {
                    "total_facts": 450,
                    "duration_ms": 115,
                    "diagnostic_count": 1
                }
            },
            "diagnostics": []
        }"#;

        let parsed: IndexingReport =
            serde_json::from_str(legacy_json).expect("legacy report JSON must deserialize");
        assert_eq!(parsed.mode, "incremental");
        assert_eq!(parsed.total_facts_ingested, 450);
        let rust = &parsed.adapter_summaries["rust"];
        assert_eq!(rust.status, AdapterRunStatus::Success);
        assert_eq!(rust.total_facts, 450);
        assert_eq!(rust.files_failed, 0);
        assert!(!parsed.has_strict_failures());
    }

    #[test]
    fn test_enriched_report_all_six_formats_and_strict_failure_detection() {
        let mut report = IndexingReport::new(Path::new("/workspace/lena")).with_mode("resume");
        report.total_duration_ms = 840;
        report.total_facts_ingested = 4_200;
        report.files_discovered = 50;
        report.files_indexed = 12;
        report.files_skipped_unchanged = 38;
        report.files_deleted_cleaned = 2;
        report.symbols_promoted = 5;

        // Diagnostics recorded before summary finalization must retain their severity counts
        report.record_diagnostic(Diagnostic {
            level: "warn".to_string(),
            file: "src/lib.rs".to_string(),
            line: 14,
            col: 3,
            symbol: "rust:core::parse<T>".to_string(),
            category: "SyntaxWarn".to_string(),
            message: "unexpected \"token\" & <tag>".to_string(),
            adapter: "rust".to_string(),
        });

        report.record_adapter_summary(
            "rust",
            AdapterSummary {
                status: AdapterRunStatus::Success,
                exit_code: Some(0),
                total_facts: 4_200,
                files_discovered: 40,
                files_parsed: 12,
                files_skipped: 28,
                files_failed: 0,
                bytes_processed: 98_304,
                duration_ms: 810,
                discover_ms: 10,
                parse_ms: 400,
                emit_ms: 190,
                ingest_ms: 210,
                ..Default::default()
            },
        );
        report.record_adapter_summary(
            "go",
            AdapterSummary {
                status: AdapterRunStatus::SkippedUnchanged,
                files_discovered: 10,
                files_skipped: 10,
                ..Default::default()
            },
        );

        // Warning alone does NOT trigger strict failure
        assert_eq!(report.adapter_summaries["rust"].warn_count, 1);
        assert_eq!(report.adapter_summaries["rust"].diagnostic_count, 1);
        assert!(!report.has_strict_failures());

        // 1. JSON roundtrip
        let json_out = report.format_report("json");
        let roundtrip: IndexingReport = serde_json::from_str(&json_out).unwrap();
        assert_eq!(roundtrip, report);

        // 2. NDJSON
        let ndjson_out = report.format_report("ndjson");
        let nd_lines: Vec<&str> = ndjson_out.lines().collect();
        assert_eq!(nd_lines.len(), 2);
        let meta_val: serde_json::Value = serde_json::from_str(nd_lines[0]).unwrap();
        assert_eq!(meta_val["meta"]["mode"], "resume");
        assert_eq!(meta_val["meta"]["files_skipped_unchanged"], 38);
        let diag_val: Diagnostic = serde_json::from_str(nd_lines[1]).unwrap();
        assert_eq!(diag_val.adapter, "rust");

        // 3. EDN / NDEDN
        let edn_out = report.format_report("edn");
        assert!(edn_out.contains(":mode :resume"));
        assert!(edn_out.contains(":symbols-promoted 5"));
        assert!(edn_out.contains(":status :skipped_unchanged"));
        assert!(edn_out.contains("\\\"token\\\""));

        // 4. Markdown
        let md_out = report.format_report("markdown");
        assert!(md_out.contains("**Mode:** `resume`"));
        assert!(md_out.contains("| rust | success | 0 | 12/28/0/40 |"));
        assert!(md_out.contains("| go | skipped_unchanged | - | 0/10/0/10 |"));

        // 5. XML (validates escaping of `<`, `>`, `&`, `"`)
        let xml_out = report.format_report("xml");
        assert!(xml_out.contains("mode=\"resume\""));
        assert!(xml_out.contains("symbols-promoted=\"5\""));
        assert!(xml_out.contains("rust:core::parse&lt;T&gt;"));
        assert!(xml_out.contains("&quot;token&quot; &amp; &lt;tag&gt;"));

        // 6. Log + write_to_disk
        let log_out = report.format_report("log");
        assert!(log_out.contains("Mode: resume"));
        assert!(log_out.contains("skipped_unchanged=38"));

        let dir = tempdir().unwrap();
        let cfg = ReportConfig {
            format: "markdown".to_string(),
            output_dir: ".lena/reports".to_string(),
            enabled: true,
        };
        let written_path = report.write_to_disk(&cfg, dir.path()).unwrap();
        assert!(written_path.exists());
        assert_eq!(written_path.extension().unwrap(), "md");

        // Strict failure triggers on error diagnostic or failed file
        report.record_diagnostic(Diagnostic {
            level: "error".to_string(),
            file: "src/broken.rs".to_string(),
            line: 1,
            col: 1,
            symbol: String::new(),
            category: "IoError".to_string(),
            message: "permission denied".to_string(),
            adapter: "rust".to_string(),
        });
        assert!(report.has_strict_failures());
    }
}
