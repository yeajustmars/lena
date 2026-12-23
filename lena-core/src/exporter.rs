// lena-core/src/exporter.rs

//! Prompt Exporting Engine (Batched `:in` Frontier BFS + Typed Arrow Projections).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mesodb_core::{
    db::{QueryInput, QueryOptions},
    types::Value,
};
use regex::Regex;
use serde::Serialize;
use thiserror::Error;

use crate::{
    arrow_decode::{col_bool, col_i64, col_string_or_empty, collect_string_pair_cols},
    config::PromptConfig,
    db::LenaDb,
};

#[derive(Error, Debug)]
pub enum ExporterError {
    #[error("Database error: {0}")]
    Database(String),
    #[error("Entity not found: {0}")]
    NotFound(String),
    #[error("Failed to parse entity data: {0}")]
    Parse(String),
    #[error("Template rendering error: {0}")]
    Template(String),
    #[error("Invalid snapshot filter pattern: {0}")]
    InvalidFilter(String),
}

#[derive(Debug, Clone)]
pub enum ExportFormat {
    Xml,
    Markdown,
    Template(String),
}

/// Collective prompt context across traversed graph nodes.
#[derive(Debug, Clone, Serialize)]
pub struct PromptGraph {
    pub root_fqsn: String,
    pub nodes: Vec<LenaContext>,
}

impl PromptGraph {
    #[must_use]
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        for node in &self.nodes {
            out.push_str(&node.to_markdown());
            out.push_str("\n\n---\n\n");
        }
        out.trim_end_matches("\n\n---\n\n").to_string()
    }

    #[must_use]
    pub fn to_xml(&self) -> String {
        let mut out = String::from("<prompt>\n");
        for node in &self.nodes {
            let xml = node.to_xml();
            for line in xml.lines() {
                out.push_str(&format!("  {line}\n"));
            }
        }
        out.push_str("</prompt>");
        out
    }
}

/// Canonical Context Intermediate Representation (IR).
#[derive(Debug, Clone, Serialize)]
pub struct LenaContext {
    pub fqsn: String,
    pub name: String,
    pub language: String,
    pub is_external: bool,
    pub location: SourceLocation,
    pub payload: Payload,
    pub callers: Vec<String>,
    pub callees: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceLocation {
    pub file: String,
    pub line: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Payload {
    pub signature: String,
    pub docs: String,
    pub raw_code: String,
}

impl LenaContext {
    #[must_use]
    pub fn to_xml(&self) -> String {
        let lang_clean = self.language.trim_start_matches(":lang/");
        let mut out = format!(
            "<entity name=\"{}\" language=\"{lang_clean}\">\n",
            self.name
        );

        if !self.is_external && self.location.file != "Unknown" && !self.location.file.is_empty() {
            out.push_str(&format!(
                "  <location file=\"{}\" line=\"{}\" />\n",
                self.location.file, self.location.line
            ));
        } else {
            out.push_str("  <external-stub />\n");
        }

        if !self.payload.signature.is_empty() {
            out.push_str("  <signature>\n");
            out.push_str(&format!(
                "    <![CDATA[\n{}\n    ]]>\n",
                self.payload.signature
            ));
            out.push_str("  </signature>\n");
        }
        if !self.payload.raw_code.is_empty() {
            out.push_str("  <source>\n");
            out.push_str(&format!(
                "    <![CDATA[\n{}\n    ]]>\n",
                self.payload.raw_code
            ));
            out.push_str("  </source>\n");
        }
        if !self.payload.docs.is_empty() {
            out.push_str("  <documentation>\n");
            out.push_str(&format!("    <![CDATA[\n{}\n    ]]>\n", self.payload.docs));
            out.push_str("  </documentation>\n");
        }
        if !self.callers.is_empty() {
            out.push_str("  <callers>\n");
            for caller in &self.callers {
                out.push_str(&format!("    <caller fqsn=\"{caller}\" />\n"));
            }
            out.push_str("  </callers>\n");
        }
        if !self.callees.is_empty() {
            out.push_str("  <callees>\n");
            for callee in &self.callees {
                out.push_str(&format!("    <callee fqsn=\"{callee}\" />\n"));
            }
            out.push_str("  </callees>\n");
        }

        out.push_str("</entity>");
        out
    }

    #[must_use]
    pub fn to_markdown(&self) -> String {
        let lang_clean = self.language.trim_start_matches(":lang/");
        let mut out = format!("### `{}`\n\n", self.name);
        out.push_str(&format!("- **Language:** `{lang_clean}`\n"));

        if !self.is_external && self.location.file != "Unknown" && !self.location.file.is_empty() {
            out.push_str(&format!(
                "- **Location:** `{}:{}`\n\n",
                self.location.file, self.location.line
            ));
        } else {
            out.push_str("- **Location:** `External Stub`\n\n");
        }

        if !self.payload.signature.is_empty() {
            out.push_str("**Signature:**\n");
            out.push_str(&format!(
                "```{}\n{}\n```\n\n",
                lang_clean.to_lowercase(),
                self.payload.signature
            ));
        }
        if !self.payload.raw_code.is_empty() {
            out.push_str("**Source:**\n");
            out.push_str(&format!(
                "```{}\n{}\n```\n\n",
                lang_clean.to_lowercase(),
                self.payload.raw_code
            ));
        }
        if !self.payload.docs.is_empty() {
            out.push_str("**Documentation:**\n");
            out.push_str(&format!("```text\n{}\n```\n\n", self.payload.docs));
        }
        if !self.callers.is_empty() {
            out.push_str("**Called By:**\n");
            for caller in &self.callers {
                out.push_str(&format!("- `{caller}`\n"));
            }
            out.push('\n');
        }
        if !self.callees.is_empty() {
            out.push_str("**Makes Calls To:**\n");
            for callee in &self.callees {
                out.push_str(&format!("- `{callee}`\n"));
            }
            out.push('\n');
        }

        out.trim_end().to_string()
    }
}

struct NodeProjection {
    fqsn: String,
    name: String,
    language: String,
    file: String,
    line: i64,
    namespace: String,
    is_external: bool,
    signature: String,
    docs: String,
    raw_code: String,
}

async fn fetch_node_projections(
    db: &Arc<LenaDb>,
    fqsns: &[String],
    include_docs: bool,
    may_need_source: bool,
) -> Result<HashMap<String, NodeProjection>, ExporterError> {
    if fqsns.is_empty() {
        return Ok(HashMap::new());
    }

    // Typed get-else projection avoids `(pull ?e [*])` EDN string rendering under OutputFormat::Arrow.
    let query = "[:find ?fqsn ?name ?lang ?file ?line ?module ?external ?sig ?doc ?raw
                  :in $ [?fqsn ...]
                  :where
                  [?e :symbol/fqsn ?fqsn]
                  [(get-else $ ?e :symbol/name \"Unknown\") ?name]
                  [(get-else $ ?e :entity/language :lang/unknown) ?lang]
                  [(get-else $ ?e :location/file \"Unknown\") ?file]
                  [(get-else $ ?e :location/start-line 0) ?line]
                  [(get-else $ ?e :symbol/module \"\") ?module]
                  [(get-else $ ?e :symbol/external false) ?external]
                  [(get-else $ ?e :code/signature \"\") ?sig]
                  [(get-else $ ?e :doc/text \"\") ?doc]
                  [(get-else $ ?e :code/raw \"\") ?raw]]";

    let input_vals: Vec<Value> = fqsns.iter().cloned().map(Value::String).collect();
    let opts = QueryOptions {
        inputs: vec![QueryInput::Collection(input_vals)],
        rules: None,
        ..Default::default()
    };

    let batches = db
        .query_batches(query, opts)
        .await
        .map_err(|e| ExporterError::Database(e.to_string()))?;

    let mut map = HashMap::new();
    for batch in &batches {
        for row in 0..batch.num_rows() {
            let fqsn = col_string_or_empty(batch, 0, row);
            if fqsn.is_empty() {
                continue;
            }
            let raw_lang = col_string_or_empty(batch, 2, row);
            let language = if raw_lang == ":lang/unknown" || raw_lang.is_empty() {
                "Unknown".to_string()
            } else {
                raw_lang
            };
            map.insert(
                fqsn.clone(),
                NodeProjection {
                    fqsn,
                    name: col_string_or_empty(batch, 1, row),
                    language,
                    file: col_string_or_empty(batch, 3, row),
                    line: col_i64(batch, 4, row).unwrap_or(0),
                    namespace: col_string_or_empty(batch, 5, row),
                    is_external: col_bool(batch, 6, row).unwrap_or(false),
                    signature: col_string_or_empty(batch, 7, row),
                    docs: if include_docs {
                        col_string_or_empty(batch, 8, row)
                    } else {
                        String::new()
                    },
                    raw_code: if may_need_source {
                        col_string_or_empty(batch, 9, row)
                    } else {
                        String::new()
                    },
                },
            );
        }
    }

    Ok(map)
}

async fn fetch_adjacent_edges(
    db: &Arc<LenaDb>,
    fqsns: &[String],
    fetch_callers: bool,
    include_external: bool,
) -> Result<HashMap<String, Vec<String>>, ExporterError> {
    if fqsns.is_empty() {
        return Ok(HashMap::new());
    }

    let query = match (fetch_callers, include_external) {
        (true, false) => {
            "[:find ?target_fqsn ?caller_fqsn
              :in $ [?target_fqsn ...]
              :where
              [?target :symbol/fqsn ?target_fqsn]
              [?cs :entity/type :type/call-site]
              [?cs :call/callee ?target]
              [?cs :call/caller ?caller]
              [?caller :symbol/fqsn ?caller_fqsn]
              (not [?caller :symbol/external true])]"
        }
        (true, true) => {
            "[:find ?target_fqsn ?caller_fqsn
              :in $ [?target_fqsn ...]
              :where
              [?target :symbol/fqsn ?target_fqsn]
              [?cs :entity/type :type/call-site]
              [?cs :call/callee ?target]
              [?cs :call/caller ?caller]
              [?caller :symbol/fqsn ?caller_fqsn]]"
        }
        (false, false) => {
            "[:find ?source_fqsn ?callee_fqsn
              :in $ [?source_fqsn ...]
              :where
              [?source :symbol/fqsn ?source_fqsn]
              [?cs :entity/type :type/call-site]
              [?cs :call/caller ?source]
              [?cs :call/callee ?callee]
              [?callee :symbol/fqsn ?callee_fqsn]
              (not [?callee :symbol/external true])]"
        }
        (false, true) => {
            "[:find ?source_fqsn ?callee_fqsn
              :in $ [?source_fqsn ...]
              :where
              [?source :symbol/fqsn ?source_fqsn]
              [?cs :entity/type :type/call-site]
              [?cs :call/caller ?source]
              [?cs :call/callee ?callee]
              [?callee :symbol/fqsn ?callee_fqsn]]"
        }
    };

    let input_vals: Vec<Value> = fqsns.iter().cloned().map(Value::String).collect();
    let opts = QueryOptions {
        inputs: vec![QueryInput::Collection(input_vals)],
        rules: None,
        ..Default::default()
    };

    let batches = db
        .query_batches(query, opts)
        .await
        .map_err(|e| ExporterError::Database(e.to_string()))?;

    let mut adj: HashMap<String, Vec<String>> = HashMap::new();
    for (k, v) in collect_string_pair_cols(&batches) {
        adj.entry(k).or_default().push(v);
    }
    for vals in adj.values_mut() {
        vals.sort();
        vals.dedup();
    }
    Ok(adj)
}

/// Retrieves a subgraph of entities starting from `root_fqsn` using batched depth-level frontier
/// queries, respecting `PromptConfig` depth, source rules, external filtering, and `max_tokens`.
pub async fn export_prompt(
    db: &Arc<LenaDb>,
    root_fqsn: &str,
    format: ExportFormat,
    config: &PromptConfig,
) -> Result<String, ExporterError> {
    let patterns: Vec<Regex> = config
        .source_patterns
        .iter()
        .filter_map(|p| Regex::new(p).ok())
        .collect();

    let may_need_source = config.include_source
        || !config.source_patterns.is_empty()
        || !config.source_namespaces.is_empty();

    let mut visited: HashSet<String> = HashSet::new();
    let mut frontier: Vec<String> = vec![root_fqsn.to_string()];
    let mut nodes: Vec<LenaContext> = Vec::new();
    let mut estimated_tokens: usize = 0;

    'bfs: for current_depth in 0..=config.depth {
        frontier.retain(|f| visited.insert(f.clone()));
        if frontier.is_empty() {
            break;
        }

        let mut projections =
            fetch_node_projections(db, &frontier, config.include_docs, may_need_source).await?;

        if current_depth == 0 && !projections.contains_key(root_fqsn) {
            return Err(ExporterError::NotFound(root_fqsn.to_string()));
        }

        let (mut callers_map, mut callees_map) = if config.call_sites {
            let callers =
                fetch_adjacent_edges(db, &frontier, true, config.include_external).await?;
            let callees =
                fetch_adjacent_edges(db, &frontier, false, config.include_external).await?;
            (callers, callees)
        } else {
            (HashMap::new(), HashMap::new())
        };

        let mut next_frontier = Vec::new();

        for fqsn in &frontier {
            let Some(proj) = projections.remove(fqsn) else {
                continue;
            };

            if proj.is_external && !config.include_external && current_depth > 0 {
                continue;
            }

            let callers = callers_map.remove(fqsn).unwrap_or_default();
            let callees = callees_map.remove(fqsn).unwrap_or_default();

            if current_depth < config.depth {
                for neighbor in callers.iter().chain(callees.iter()) {
                    if !visited.contains(neighbor) {
                        next_frontier.push(neighbor.clone());
                    }
                }
            }

            let force_source = config.include_source
                || config
                    .source_namespaces
                    .iter()
                    .any(|ns| proj.namespace.starts_with(ns))
                || patterns.iter().any(|re| re.is_match(&proj.name));

            let context = LenaContext {
                fqsn: proj.fqsn,
                name: proj.name,
                language: proj.language,
                is_external: proj.is_external,
                location: SourceLocation {
                    file: proj.file,
                    line: proj.line,
                },
                payload: Payload {
                    signature: proj.signature,
                    docs: proj.docs,
                    raw_code: if force_source {
                        proj.raw_code
                    } else {
                        String::new()
                    },
                },
                callers,
                callees,
            };

            // Rough token estimation (1 token ~= 4 chars). Always include root node, then enforce guardrail.
            let node_tokens = context.to_markdown().len() / 4;
            if let Some(max) = config.max_tokens
                && !nodes.is_empty()
                && estimated_tokens + node_tokens > max
            {
                break 'bfs;
            }
            estimated_tokens += node_tokens;
            nodes.push(context);
        }

        frontier = next_frontier;
    }

    let graph = PromptGraph {
        root_fqsn: root_fqsn.to_string(),
        nodes,
    };

    match format {
        ExportFormat::Xml => Ok(graph.to_xml()),
        ExportFormat::Markdown => Ok(graph.to_markdown()),
        ExportFormat::Template(tpl_str) => {
            let mut env = minijinja::Environment::new();
            env.add_template("prompt", &tpl_str)
                .map_err(|e| ExporterError::Template(e.to_string()))?;
            let tmpl = env
                .get_template("prompt")
                .map_err(|e| ExporterError::Template(e.to_string()))?;
            tmpl.render(&graph)
                .map_err(|e| ExporterError::Template(e.to_string()))
        }
    }
}

const DEFAULT_SNAPSHOT_IGNORES: &[&str] = &[
    "target",
    ".git",
    ".lena",
    "Cargo.lock",
    "docs",
    "node_modules",
];

/// Fine-grained Unix glob and regular-expression filter rules for `lena snapshot`.
///
/// Precedence:
/// 1. **Excludes win:** Any path matching `exclude_files` (`-x`) or `exclude_patterns` (`-X`) is
///    always omitted.
/// 2. **Includes form a union whitelist:** When at least one `include_files` (`-i`) or
///    `include_patterns` (`-I`) rule is supplied, a non-excluded file is included if and only if
///    it matches at least one include rule.
/// 3. **Default ignores:** Standard workspace artifacts (`target`, `.git`, `.lena`, `Cargo.lock`,
///    `docs`, `node_modules`) are skipped unless explicitly referenced by an include rule.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotFilterOptions {
    /// Standard Unix file/path globs to include (`-i, --include-file`).
    pub include_files: Vec<String>,
    /// Regular expressions matched against normalized relative paths to include (`-I, --include-pattern`).
    pub include_patterns: Vec<String>,
    /// Standard Unix file/path globs to exclude (`-x, --exclude-file`).
    pub exclude_files: Vec<String>,
    /// Regular expressions matched against normalized relative paths to exclude (`-X, --exclude-pattern`).
    pub exclude_patterns: Vec<String>,
}

#[derive(Debug)]
struct CompiledGlob {
    exact_re: Regex,
    subtree_re: Option<Regex>,
    is_path_glob: bool,
    dir_only: bool,
}

impl CompiledGlob {
    fn compile(raw: &str, is_exclude: bool) -> Result<Self, ExporterError> {
        if raw.is_empty() {
            return Err(ExporterError::InvalidFilter(
                "glob pattern cannot be empty".to_string(),
            ));
        }

        let mut pat = raw;
        while let Some(rest) = pat.strip_prefix("./") {
            pat = rest;
        }

        let dir_only = pat.ends_with('/');
        let core = pat.trim_end_matches('/');
        if core.is_empty() {
            return Err(ExporterError::InvalidFilter(format!(
                "invalid glob pattern '{raw}'"
            )));
        }

        let is_path_glob = core.contains('/');
        let body = glob_body_to_regex(core)?;
        let exact_re = Regex::new(&format!("^{body}$"))
            .map_err(|e| ExporterError::InvalidFilter(format!("invalid glob '{raw}': {e}")))?;

        let has_wildcards = core.contains(['*', '?', '[', '{']);
        let subtree_re =
            if is_path_glob && (dir_only || (is_exclude && !has_wildcards)) {
                Some(Regex::new(&format!("^{body}/.*$")).map_err(|e| {
                    ExporterError::InvalidFilter(format!("invalid glob '{raw}': {e}"))
                })?)
            } else {
                None
            };

        Ok(Self {
            exact_re,
            subtree_re,
            is_path_glob,
            dir_only,
        })
    }

    fn matches_exclude_dir(&self, dir_rel_path: &str, dir_name: &str) -> bool {
        if self.is_path_glob {
            self.exact_re.is_match(dir_rel_path)
                || self
                    .subtree_re
                    .as_ref()
                    .is_some_and(|re| re.is_match(dir_rel_path))
        } else {
            self.exact_re.is_match(dir_name)
        }
    }

    fn matches_exclude_file(&self, rel_path: &str, file_name: &str) -> bool {
        if self.is_path_glob {
            if self
                .subtree_re
                .as_ref()
                .is_some_and(|re| re.is_match(rel_path))
            {
                return true;
            }
            !self.dir_only && self.exact_re.is_match(rel_path)
        } else if self.dir_only {
            parent_dir_segments(rel_path).any(|seg| self.exact_re.is_match(seg))
        } else {
            self.exact_re.is_match(file_name)
                || parent_dir_segments(rel_path).any(|seg| self.exact_re.is_match(seg))
        }
    }

    fn matches_include_file(&self, rel_path: &str, file_name: &str) -> bool {
        if self.is_path_glob {
            if self.dir_only {
                self.subtree_re
                    .as_ref()
                    .is_some_and(|re| re.is_match(rel_path))
            } else {
                self.exact_re.is_match(rel_path)
            }
        } else if self.dir_only {
            parent_dir_segments(rel_path).any(|seg| self.exact_re.is_match(seg))
        } else {
            self.exact_re.is_match(file_name)
        }
    }
}

fn parent_dir_segments(rel_path: &str) -> impl Iterator<Item = &str> {
    let parent_part = rel_path.rsplit_once('/').map_or("", |(dirs, _)| dirs);
    parent_part.split('/').filter(|s| !s.is_empty())
}

/// Translates a Unix glob body (`*`, `**`, `**/`, `?`, `[abc]`, `[!a-z]`, `{a,b}`, `\x`) into an
/// unanchored regular expression fragment.
pub fn glob_to_regex(glob: &str) -> Result<Regex, ExporterError> {
    let body = glob_body_to_regex(glob)?;
    Regex::new(&format!("^{body}$"))
        .map_err(|e| ExporterError::InvalidFilter(format!("invalid glob '{glob}': {e}")))
}

fn glob_body_to_regex(pattern: &str) -> Result<String, ExporterError> {
    let chars: Vec<char> = pattern.chars().collect();
    let len = chars.len();
    let mut i = 0usize;
    let mut out = String::with_capacity(len * 2);
    let mut brace_depth = 0usize;

    while i < len {
        match chars[i] {
            '\\' => {
                if i + 1 < len {
                    out.push_str(&regex::escape(&chars[i + 1].to_string()));
                    i += 2;
                } else {
                    out.push_str("\\\\");
                    i += 1;
                }
            }
            '*' => {
                if i + 1 < len && chars[i + 1] == '*' {
                    if i + 2 < len && chars[i + 2] == '/' {
                        out.push_str("(?:[^/]+/)*");
                        i += 3;
                    } else {
                        out.push_str(".*");
                        i += 2;
                    }
                } else {
                    out.push_str("[^/]*");
                    i += 1;
                }
            }
            '?' => {
                out.push_str("[^/]");
                i += 1;
            }
            '[' => {
                let start = i;
                i += 1;
                let mut class_buf = String::from("[");
                if i < len && (chars[i] == '!' || chars[i] == '^') {
                    class_buf.push('^');
                    i += 1;
                }
                if i < len && chars[i] == ']' {
                    class_buf.push_str("\\]");
                    i += 1;
                }
                let mut closed = false;
                while i < len {
                    if chars[i] == '\\' && i + 1 < len {
                        class_buf.push('\\');
                        class_buf.push(chars[i + 1]);
                        i += 2;
                    } else if chars[i] == ']' {
                        class_buf.push(']');
                        i += 1;
                        closed = true;
                        break;
                    } else {
                        class_buf.push(chars[i]);
                        i += 1;
                    }
                }
                if !closed {
                    return Err(ExporterError::InvalidFilter(format!(
                        "unclosed character class '[' in glob '{pattern}' at byte {start}"
                    )));
                }
                out.push_str(&class_buf);
            }
            '{' => {
                brace_depth += 1;
                out.push_str("(?:");
                i += 1;
            }
            '}' if brace_depth > 0 => {
                brace_depth -= 1;
                out.push(')');
                i += 1;
            }
            ',' if brace_depth > 0 => {
                out.push('|');
                i += 1;
            }
            ch => {
                out.push_str(&regex::escape(&ch.to_string()));
                i += 1;
            }
        }
    }

    if brace_depth != 0 {
        return Err(ExporterError::InvalidFilter(format!(
            "unclosed brace '{{' in glob '{pattern}'"
        )));
    }

    Ok(out)
}

struct CompiledSnapshotFilters {
    include_globs: Vec<CompiledGlob>,
    include_regexes: Vec<Regex>,
    exclude_globs: Vec<CompiledGlob>,
    exclude_regexes: Vec<Regex>,
    active_default_ignores: HashSet<&'static str>,
}

impl CompiledSnapshotFilters {
    fn compile(opts: &SnapshotFilterOptions) -> Result<Self, ExporterError> {
        let mut include_globs = Vec::with_capacity(opts.include_files.len());
        for g in &opts.include_files {
            include_globs.push(CompiledGlob::compile(g, false)?);
        }

        let mut include_regexes = Vec::with_capacity(opts.include_patterns.len());
        for p in &opts.include_patterns {
            include_regexes.push(Regex::new(p).map_err(|e| {
                ExporterError::InvalidFilter(format!("invalid include regex '{p}': {e}"))
            })?);
        }

        let mut exclude_globs = Vec::with_capacity(opts.exclude_files.len());
        for g in &opts.exclude_files {
            exclude_globs.push(CompiledGlob::compile(g, true)?);
        }

        let mut exclude_regexes = Vec::with_capacity(opts.exclude_patterns.len());
        for p in &opts.exclude_patterns {
            exclude_regexes.push(Regex::new(p).map_err(|e| {
                ExporterError::InvalidFilter(format!("invalid exclude regex '{p}': {e}"))
            })?);
        }

        // Lift any default ignore entry that the caller explicitly mentioned in an include flag
        let mut active_default_ignores: HashSet<&'static str> =
            DEFAULT_SNAPSHOT_IGNORES.iter().copied().collect();
        for raw_inc in opts
            .include_files
            .iter()
            .chain(opts.include_patterns.iter())
        {
            active_default_ignores.retain(|&ignored| {
                if raw_inc.contains(ignored) {
                    return false;
                }
                if ignored == "Cargo.lock" && raw_inc.contains(".lock") {
                    return false;
                }
                true
            });
        }

        Ok(Self {
            include_globs,
            include_regexes,
            exclude_globs,
            exclude_regexes,
            active_default_ignores,
        })
    }

    fn has_includes(&self) -> bool {
        !self.include_globs.is_empty() || !self.include_regexes.is_empty()
    }

    fn should_skip_dir(&self, dir_rel_path: &str, dir_name: &str) -> bool {
        if self.active_default_ignores.contains(dir_name) {
            return true;
        }
        self.exclude_globs
            .iter()
            .any(|g| g.matches_exclude_dir(dir_rel_path, dir_name))
    }

    fn should_include_file(&self, rel_path: &str, file_name: &str) -> bool {
        if self.active_default_ignores.contains(file_name) {
            return false;
        }
        if self
            .exclude_globs
            .iter()
            .any(|g| g.matches_exclude_file(rel_path, file_name))
            || self.exclude_regexes.iter().any(|re| re.is_match(rel_path))
        {
            return false;
        }

        if !self.has_includes() {
            return true;
        }

        self.include_globs
            .iter()
            .any(|g| g.matches_include_file(rel_path, file_name))
            || self.include_regexes.iter().any(|re| re.is_match(rel_path))
    }
}

/// Exports an entire directory into a formatted string (Markdown or XML) with default ignore rules.
pub fn export_directory(dir: &Path, format: ExportFormat) -> Result<String, ExporterError> {
    export_directory_with_options(dir, format, &SnapshotFilterOptions::default())
}

/// Exports a directory (or single file) into a formatted string (Markdown or XML) applying
/// fine-grained Unix glob and regex include/exclude filters.
pub fn export_directory_with_options(
    dir: &Path,
    format: ExportFormat,
    filters: &SnapshotFilterOptions,
) -> Result<String, ExporterError> {
    if matches!(format, ExportFormat::Template(_)) {
        return Err(ExporterError::Template(
            "Templates not supported for directory exports".into(),
        ));
    }

    let compiled = CompiledSnapshotFilters::compile(filters)?;
    let mut files = Vec::new();
    collect_files_filtered(dir, dir, &compiled, &mut files)
        .map_err(|e| ExporterError::Parse(e.to_string()))?;
    files.sort();

    let mut out = String::new();
    match format {
        ExportFormat::Xml => {
            out.push_str(&format!("<directory path=\"{}\">\n", dir.display()));
            for file in files {
                if let Ok(content) = fs::read_to_string(&file) {
                    out.push_str(&format!("  <file path=\"{}\">\n", file.display()));
                    out.push_str(&format!("    <![CDATA[\n{content}\n    ]]>\n"));
                    out.push_str("  </file>\n");
                }
            }
            out.push_str("</directory>");
        }
        ExportFormat::Markdown => {
            out.push_str(&format!("Project Path: {}\n\n", dir.display()));
            for file in files {
                if let Ok(content) = fs::read_to_string(&file) {
                    let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("txt");
                    out.push_str(&format!("`{}`:\n", file.display()));
                    out.push_str(&format!("```{ext}\n{content}\n```\n\n"));
                }
            }
        }
        ExportFormat::Template(_) => unreachable!(),
    }

    Ok(out.trim_end().to_string())
}

fn snapshot_rel_path(root: &Path, candidate: &Path) -> String {
    if root == candidate {
        return candidate
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
    }
    lena_protocol::manifest::normalize_rel_path(root, candidate)
}

fn collect_files_filtered(
    root: &Path,
    current: &Path,
    filters: &CompiledSnapshotFilters,
    files: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    if !current.is_dir() {
        if current.is_file() {
            let file_name = current
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let rel_path = snapshot_rel_path(root, current);
            if filters.should_include_file(&rel_path, file_name) {
                files.push(current.to_path_buf());
            }
        }
        return Ok(());
    }

    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let rel_path = snapshot_rel_path(root, &path);

        if path.is_dir() {
            if filters.should_skip_dir(&rel_path, name) {
                continue;
            }
            collect_files_filtered(root, &path, filters, files)?;
        } else if filters.should_include_file(&rel_path, name) {
            files.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesodb_core::transactor::Fact;
    use tempfile::tempdir;

    #[test]
    fn test_format_xml_and_markdown() {
        let ctx = LenaContext {
            fqsn: "rust:crate::add".to_string(),
            name: "add".to_string(),
            is_external: false,
            language: ":lang/rust".to_string(),
            location: SourceLocation {
                file: "src/lib.rs".to_string(),
                line: 10,
            },
            payload: Payload {
                signature: "fn add(a: i32) -> i32".to_string(),
                docs: "Adds numbers".to_string(),
                raw_code: "fn add(a: i32) -> i32 { a + 1 }".to_string(),
            },
            callers: vec!["rust:crate::main".to_string()],
            callees: vec![],
        };

        let xml = ctx.to_xml();
        assert!(xml.contains("<entity name=\"add\" language=\"rust\">"));
        assert!(xml.contains("<source>"));
        assert!(xml.contains("a + 1"));

        let md = ctx.to_markdown();
        assert!(md.contains("### `add`"));
        assert!(md.contains("**Source:**"));
        assert!(md.contains("a + 1"));
    }

    #[tokio::test]
    async fn test_export_prompt_not_found() {
        let dir = tempdir().unwrap();
        let db = Arc::new(LenaDb::open(dir.path().join("not_found.db")).unwrap());
        let config = PromptConfig::default();

        let res = export_prompt(&db, "rust:missing::func", ExportFormat::Xml, &config).await;
        assert!(matches!(res, Err(ExporterError::NotFound(_))));
        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_prompt_batched_traversal_external_filtering_and_budget() {
        let dir = tempdir().unwrap();
        let db = Arc::new(LenaDb::open(dir.path().join("prompt_batch.db")).unwrap());

        let facts = vec![
            Fact {
                e: 1,
                ident: ":symbol/fqsn".into(),
                v: Value::String("rust:root".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 1,
                ident: ":symbol/name".into(),
                v: Value::String("root_fn".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 1,
                ident: ":entity/language".into(),
                v: Value::Keyword(":lang/rust".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 1,
                ident: ":doc/text".into(),
                v: Value::String("root doc".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 1,
                ident: ":code/raw".into(),
                v: Value::String("fn root_fn() {}".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 2,
                ident: ":symbol/fqsn".into(),
                v: Value::String("rust:target1".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 2,
                ident: ":symbol/name".into(),
                v: Value::String("match_target1".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 2,
                ident: ":code/raw".into(),
                v: Value::String("fn match_target1() { 42 }".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 3,
                ident: ":symbol/fqsn".into(),
                v: Value::String("rust:target2".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 3,
                ident: ":symbol/name".into(),
                v: Value::String("miss_target2".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 4,
                ident: ":symbol/fqsn".into(),
                v: Value::String("rust:std::exit".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 4,
                ident: ":symbol/name".into(),
                v: Value::String("exit".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 4,
                ident: ":symbol/external".into(),
                v: Value::Boolean(true),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 10,
                ident: ":entity/type".into(),
                v: Value::Keyword(":type/call-site".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 10,
                ident: ":call/caller".into(),
                v: Value::Ref(1),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 10,
                ident: ":call/callee".into(),
                v: Value::Ref(2),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 11,
                ident: ":entity/type".into(),
                v: Value::Keyword(":type/call-site".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 11,
                ident: ":call/caller".into(),
                v: Value::Ref(2),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 11,
                ident: ":call/callee".into(),
                v: Value::Ref(3),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 12,
                ident: ":entity/type".into(),
                v: Value::Keyword(":type/call-site".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 12,
                ident: ":call/caller".into(),
                v: Value::Ref(1),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 12,
                ident: ":call/callee".into(),
                v: Value::Ref(4),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
        ];
        db.transact_facts(facts).await.unwrap();

        let mut config = PromptConfig {
            depth: 1,
            include_docs: false,
            source_patterns: vec!["^match_".to_string()],
            ..Default::default()
        };

        let md = export_prompt(&db, "rust:root", ExportFormat::Markdown, &config)
            .await
            .unwrap();
        assert!(md.contains("root_fn"));
        assert!(md.contains("match_target1"));
        assert!(md.contains("fn match_target1() { 42 }"));
        assert!(!md.contains("fn root_fn() {}"));
        assert!(!md.contains("miss_target2"));
        assert!(!md.contains("root doc"));
        assert!(
            !md.contains("rust:std::exit"),
            "External stubs must be excluded by default"
        );

        // Token budget guardrail
        config.max_tokens = Some(2);
        let md_truncated = export_prompt(&db, "rust:root", ExportFormat::Markdown, &config)
            .await
            .unwrap();
        assert!(md_truncated.contains("root_fn"));
        assert!(!md_truncated.contains("match_target1"));

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_prompt_multihop_source_modes_external_toggle_and_formats() {
        let dir = tempdir().unwrap();
        let db = Arc::new(LenaDb::open(dir.path().join("prompt_modes.db")).unwrap());
        let f = |e, ident: &str, v| Fact {
            e,
            ident: ident.into(),
            v,
            op: true,
            cas_old_v: None,
            valid_time: None,
        };

        db.transact_facts(vec![
            f(1, ":symbol/fqsn", Value::String("rust:app::entry".into())),
            f(1, ":symbol/name", Value::String("entry".into())),
            f(1, ":symbol/module", Value::String("app::core".into())),
            f(1, ":entity/language", Value::Keyword(":lang/rust".into())),
            f(
                1,
                ":code/raw",
                Value::String("fn entry() { mid(); }".into()),
            ),
            f(2, ":symbol/fqsn", Value::String("rust:app::mid".into())),
            f(2, ":symbol/name", Value::String("mid".into())),
            f(2, ":symbol/module", Value::String("app::svc".into())),
            f(2, ":code/raw", Value::String("fn mid() { leaf(); }".into())),
            f(3, ":symbol/fqsn", Value::String("rust:app::leaf".into())),
            f(3, ":symbol/name", Value::String("leaf".into())),
            f(3, ":symbol/module", Value::String("app::util".into())),
            f(3, ":code/raw", Value::String("fn leaf() {}".into())),
            f(4, ":symbol/fqsn", Value::String("rust:ext::log".into())),
            f(4, ":symbol/name", Value::String("log".into())),
            f(4, ":symbol/external", Value::Boolean(true)),
            f(10, ":entity/type", Value::Keyword(":type/call-site".into())),
            f(10, ":call/caller", Value::Ref(1)),
            f(10, ":call/callee", Value::Ref(2)),
            f(11, ":entity/type", Value::Keyword(":type/call-site".into())),
            f(11, ":call/caller", Value::Ref(2)),
            f(11, ":call/callee", Value::Ref(3)),
            f(12, ":entity/type", Value::Keyword(":type/call-site".into())),
            f(12, ":call/caller", Value::Ref(1)),
            f(12, ":call/callee", Value::Ref(4)),
        ])
        .await
        .unwrap();

        // 1. Multi-hop BFS (depth=2) + source_namespaces selective raw code
        let ns_cfg = PromptConfig {
            depth: 2,
            source_namespaces: vec!["app::svc".to_string()],
            ..Default::default()
        };

        let md = export_prompt(&db, "rust:app::entry", ExportFormat::Markdown, &ns_cfg)
            .await
            .unwrap();
        assert!(md.contains("### `entry`"));
        assert!(md.contains("### `mid`"));
        assert!(md.contains("### `leaf`"));
        assert!(md.contains("fn mid() { leaf(); }"));
        assert!(!md.contains("fn entry() { mid(); }"));
        assert!(!md.contains("fn leaf() {}"));
        assert!(!md.contains("rust:ext::log"));

        // 2. include_source=true + include_external=true in XML
        let full_cfg = PromptConfig {
            depth: 1,
            include_source: true,
            include_external: true,
            ..Default::default()
        };

        let xml = export_prompt(&db, "rust:app::entry", ExportFormat::Xml, &full_cfg)
            .await
            .unwrap();
        assert!(xml.contains("fn entry() { mid(); }"));
        assert!(xml.contains("fn mid() { leaf(); }"));
        assert!(xml.contains("<entity name=\"log\""));
        assert!(xml.contains("<external-stub />"));

        // 3. Template rendering over PromptGraph
        let rendered = export_prompt(
            &db,
            "rust:app::entry",
            ExportFormat::Template("root={{ root_fqsn }} count={{ nodes|length }}".to_string()),
            &full_cfg,
        )
        .await
        .unwrap();
        assert_eq!(rendered, "root=rust:app::entry count=3");

        // 4. Hard max_tokens=1 guardrail keeps root and refuses all non-root nodes
        let tight_cfg = PromptConfig {
            depth: 2,
            max_tokens: Some(1),
            ..Default::default()
        };
        let tight = export_prompt(&db, "rust:app::entry", ExportFormat::Markdown, &tight_cfg)
            .await
            .unwrap();
        assert!(tight.contains("### `entry`"));
        assert!(!tight.contains("### `mid`"));
        assert!(!tight.contains("### `leaf`"));

        db.shutdown().await.unwrap();
    }

    #[test]
    fn test_glob_to_regex_features_and_error_handling() {
        let star = glob_to_regex("*.{rs,toml}").unwrap();
        assert!(star.is_match("Cargo.toml"));
        assert!(star.is_match("lib.rs"));
        assert!(!star.is_match("src/lib.rs"));
        assert!(!star.is_match("lib_rs"));

        let globstar = glob_to_regex("src/**/test_?.rs").unwrap();
        assert!(globstar.is_match("src/test_1.rs"));
        assert!(globstar.is_match("src/a/b/test_x.rs"));
        assert!(!globstar.is_match("src/test_12.rs"));

        let neg_class = glob_to_regex("[!._]*.py").unwrap();
        assert!(neg_class.is_match("worker.py"));
        assert!(!neg_class.is_match("_private.py"));
        assert!(!neg_class.is_match(".hidden.py"));

        assert!(matches!(
            glob_to_regex("[unclosed"),
            Err(ExporterError::InvalidFilter(_))
        ));
        assert!(matches!(
            glob_to_regex("{a,b"),
            Err(ExporterError::InvalidFilter(_))
        ));
    }

    #[test]
    fn test_snapshot_filter_include_exclude_globs_regexes_and_precedence() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/sub")).unwrap();
        fs::create_dir_all(root.join("benches")).unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();

        fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(root.join("Cargo.lock"), "# lockfile\n").unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn lib_fn() {}\n").unwrap();
        fs::write(root.join("src/lib_test.rs"), "fn test_it() {}\n").unwrap();
        fs::write(root.join("src/sub/mod.rs"), "pub mod inner;\n").unwrap();
        fs::write(root.join("benches/bench.rs"), "fn bench_it() {}\n").unwrap();
        fs::write(root.join("target/debug/gen.rs"), "fn ignored_target() {}\n").unwrap();
        fs::write(root.join("docs/guide.md"), "# Guide\n").unwrap();

        // 1. Default behavior skips Cargo.lock, target/, and docs/
        let default_xml = export_directory(root, ExportFormat::Xml).unwrap();
        assert!(default_xml.contains("Cargo.toml"));
        assert!(default_xml.contains("lib_fn"));
        assert!(default_xml.contains("bench_it"));
        assert!(!default_xml.contains("lockfile"));
        assert!(!default_xml.contains("ignored_target"));
        assert!(!default_xml.contains("# Guide"));

        // 2. Include glob (`-i`) + exclude glob (`-x`) + exclude regex (`-X`) — excludes win,
        //    and `target/` stays pruned automatically
        let filtered = export_directory_with_options(
            root,
            ExportFormat::Xml,
            &SnapshotFilterOptions {
                include_files: vec!["*.{rs,toml}".to_string()],
                include_patterns: vec![],
                exclude_files: vec!["*_test.rs".to_string(), "benches/".to_string()],
                exclude_patterns: vec![r"^src/sub/".to_string()],
            },
        )
        .unwrap();
        assert!(filtered.contains("Cargo.toml"));
        assert!(filtered.contains("lib_fn"));
        assert!(!filtered.contains("test_it"));
        assert!(!filtered.contains("bench_it"));
        assert!(!filtered.contains("pub mod inner;"));
        assert!(!filtered.contains("ignored_target"));

        // 3. Explicit include overrides default ignores (`Cargo.lock` and `docs/`)
        let explicit_override = export_directory_with_options(
            root,
            ExportFormat::Markdown,
            &SnapshotFilterOptions {
                include_files: vec!["Cargo.lock".to_string(), "docs/".to_string()],
                include_patterns: vec![r"^src/sub/mod\.rs$".to_string()],
                exclude_files: vec![],
                exclude_patterns: vec![],
            },
        )
        .unwrap();
        assert!(explicit_override.contains("# lockfile"));
        assert!(explicit_override.contains("# Guide"));
        assert!(explicit_override.contains("pub mod inner;"));
        assert!(!explicit_override.contains("lib_fn"));
    }
}
