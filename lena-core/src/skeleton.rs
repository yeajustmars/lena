// lena-core/src/skeleton.rs

//! Call Graph Skeleton Generator (Batched `:in` Frontier BFS over Arrow `RecordBatch`es).

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use mesodb_core::{
    db::{QueryInput, QueryOptions},
    types::Value,
};
use thiserror::Error;

use crate::{arrow_decode::collect_string_pair_cols, db::LenaDb};

#[derive(Error, Debug)]
pub enum SkeletonError {
    #[error("Database error: {0}")]
    Database(String),
    #[error("Failed to parse entity data: {0}")]
    Parse(String),
}

#[derive(Debug, Clone, Copy)]
pub enum SkeletonFormat {
    Indented,
    Mermaid,
    Dot,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edge {
    pub caller: String,
    pub callee: String,
}

/// Builds a bounded call-graph skeleton using one batched Arrow query per depth level.
///
/// * `invert`: when `true`, traverses upstream (callers) instead of downstream (callees).
/// * `include_external`: when `false` (default), excludes `:symbol/external true` symbols.
pub async fn generate_skeleton(
    db: &Arc<LenaDb>,
    root_fqsn: &str,
    max_depth: usize,
    format: SkeletonFormat,
    invert: bool,
    include_external: bool,
) -> Result<String, SkeletonError> {
    let mut edge_set: BTreeSet<Edge> = BTreeSet::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut frontier: Vec<String> = vec![root_fqsn.to_string()];

    let query = build_frontier_query(invert, include_external);

    for _depth in 0..max_depth {
        frontier.retain(|f| visited.insert(f.clone()));
        if frontier.is_empty() {
            break;
        }

        let input_vals: Vec<Value> = frontier.iter().cloned().map(Value::String).collect();
        let opts = QueryOptions {
            inputs: vec![QueryInput::Collection(input_vals)],
            rules: None,
            ..Default::default()
        };

        let batches = db
            .query_batches(query, opts)
            .await
            .map_err(|e| SkeletonError::Database(e.to_string()))?;

        let mut next_frontier = Vec::new();
        for (src_fqsn, dst_fqsn) in collect_string_pair_cols(&batches) {
            if invert {
                edge_set.insert(Edge {
                    caller: dst_fqsn.clone(),
                    callee: src_fqsn,
                });
            } else {
                edge_set.insert(Edge {
                    caller: src_fqsn,
                    callee: dst_fqsn.clone(),
                });
            }
            if !visited.contains(&dst_fqsn) {
                next_frontier.push(dst_fqsn);
            }
        }

        frontier = next_frontier;
    }

    let edges: Vec<Edge> = edge_set.into_iter().collect();
    Ok(format_skeleton(root_fqsn, &edges, format, invert))
}

fn build_frontier_query(invert: bool, include_external: bool) -> &'static str {
    match (invert, include_external) {
        (false, false) => {
            "[:find ?src_fqsn ?dst_fqsn
              :in $ [?src_fqsn ...]
              :where
              [?src :symbol/fqsn ?src_fqsn]
              [?cs :entity/type :type/call-site]
              [?cs :call/caller ?src]
              [?cs :call/callee ?dst]
              [?dst :symbol/fqsn ?dst_fqsn]
              (not [?dst :symbol/external true])]"
        }
        (false, true) => {
            "[:find ?src_fqsn ?dst_fqsn
              :in $ [?src_fqsn ...]
              :where
              [?src :symbol/fqsn ?src_fqsn]
              [?cs :entity/type :type/call-site]
              [?cs :call/caller ?src]
              [?cs :call/callee ?dst]
              [?dst :symbol/fqsn ?dst_fqsn]]"
        }
        (true, false) => {
            "[:find ?src_fqsn ?dst_fqsn
              :in $ [?src_fqsn ...]
              :where
              [?src :symbol/fqsn ?src_fqsn]
              [?cs :entity/type :type/call-site]
              [?cs :call/callee ?src]
              [?cs :call/caller ?dst]
              [?dst :symbol/fqsn ?dst_fqsn]
              (not [?dst :symbol/external true])]"
        }
        (true, true) => {
            "[:find ?src_fqsn ?dst_fqsn
              :in $ [?src_fqsn ...]
              :where
              [?src :symbol/fqsn ?src_fqsn]
              [?cs :entity/type :type/call-site]
              [?cs :call/callee ?src]
              [?cs :call/caller ?dst]
              [?dst :symbol/fqsn ?dst_fqsn]]"
        }
    }
}

fn format_skeleton(root: &str, edges: &[Edge], format: SkeletonFormat, invert: bool) -> String {
    match format {
        SkeletonFormat::Mermaid => {
            let mut out = String::from("```mermaid\ngraph TD\n");
            for edge in edges {
                let caller_id = sanitize_node_id(&edge.caller);
                let callee_id = sanitize_node_id(&edge.callee);
                out.push_str(&format!(
                    "    {caller_id}[\"{}\"] --> {callee_id}[\"{}\"]\n",
                    sanitize_mermaid_label(&edge.caller),
                    sanitize_mermaid_label(&edge.callee),
                ));
            }
            if edges.is_empty() {
                let root_id = sanitize_node_id(root);
                out.push_str(&format!(
                    "    {root_id}[\"{}\"]\n",
                    sanitize_mermaid_label(root)
                ));
            }
            out.push_str("```");
            out
        }
        SkeletonFormat::Dot => {
            let mut out = String::from("digraph G {\n");
            for edge in edges {
                out.push_str(&format!(
                    "    \"{}\" -> \"{}\";\n",
                    sanitize_dot_label(&edge.caller),
                    sanitize_dot_label(&edge.callee),
                ));
            }
            if edges.is_empty() {
                out.push_str(&format!("    \"{}\";\n", sanitize_dot_label(root)));
            }
            out.push('}');
            out
        }
        SkeletonFormat::Indented => {
            let mut out = String::new();
            let mut path_visited = HashSet::new();
            build_indented(root, root, edges, 0, &mut path_visited, &mut out, invert);
            out.trim_end().to_string()
        }
    }
}

fn build_indented(
    root: &str,
    node: &str,
    edges: &[Edge],
    depth: usize,
    path_visited: &mut HashSet<String>,
    out: &mut String,
    invert: bool,
) {
    let indent = "  ".repeat(depth);
    let label = if node == root {
        format!("\x1b[1m{node}\x1b[0m")
    } else {
        node.to_string()
    };

    if path_visited.contains(node) {
        out.push_str(&format!("{indent}└── {label} (recursive cycle)\n"));
        return;
    }

    out.push_str(&format!("{indent}└── {label}\n"));
    path_visited.insert(node.to_string());

    if invert {
        for edge in edges.iter().filter(|e| e.callee == node) {
            build_indented(
                root,
                &edge.caller,
                edges,
                depth + 1,
                path_visited,
                out,
                invert,
            );
        }
    } else {
        for edge in edges.iter().filter(|e| e.caller == node) {
            build_indented(
                root,
                &edge.callee,
                edges,
                depth + 1,
                path_visited,
                out,
                invert,
            );
        }
    }

    path_visited.remove(node);
}

fn sanitize_node_id(fqsn: &str) -> String {
    let mut safe = String::with_capacity(fqsn.len() + 3);
    safe.push_str("id_");
    for ch in fqsn.chars() {
        match ch {
            'a'..='z' | 'A'..='Z' | '0'..='9' => safe.push(ch),
            _ => safe.push('_'),
        }
    }
    safe
}

fn sanitize_mermaid_label(s: &str) -> String {
    s.replace('"', "#quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\n', " ")
}

fn sanitize_dot_label(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_format_mermaid_and_dot() {
        let edges = vec![
            Edge {
                caller: "A".into(),
                callee: "B".into(),
            },
            Edge {
                caller: "A".into(),
                callee: "C".into(),
            },
        ];
        let mermaid = format_skeleton("A", &edges, SkeletonFormat::Mermaid, false);
        assert!(mermaid.contains("graph TD"));
        assert!(mermaid.contains("id_A[\"A\"] --> id_B[\"B\"]"));
        assert!(mermaid.contains("id_A[\"A\"] --> id_C[\"C\"]"));

        let dot = format_skeleton("A", &edges, SkeletonFormat::Dot, false);
        assert!(dot.contains("digraph G {"));
        assert!(dot.contains("\"A\" -> \"B\";"));
    }

    #[test]
    fn test_format_indented_cycle() {
        let edges = vec![
            Edge {
                caller: "A".into(),
                callee: "B".into(),
            },
            Edge {
                caller: "B".into(),
                callee: "A".into(),
            },
        ];
        let indented = format_skeleton("A", &edges, SkeletonFormat::Indented, false);
        assert!(indented.contains("└── \x1b[1mA\x1b[0m"));
        assert!(indented.contains("  └── B"));
        assert!(indented.contains("    └── \x1b[1mA\x1b[0m (recursive cycle)"));
    }

    #[tokio::test]
    async fn test_generate_skeleton_depth_and_external_filtering() {
        let dir = tempdir().unwrap();
        let db = Arc::new(LenaDb::open(dir.path().join("skeleton.db")).unwrap());

        let edn = b"\
            [[:db/add 10 :symbol/fqsn \"root\"]]\n\
            [[:db/add 11 :symbol/fqsn \"child1\"]]\n\
            [[:db/add 12 :symbol/fqsn \"child2\"]]\n\
            [[:db/add 13 :symbol/fqsn \"std::println\"] [:db/add 13 :symbol/external true]]\n\
            [[:db/add 20 :entity/type :type/call-site] [:db/add 20 :call/caller 10] [:db/add 20 :call/callee 11]]\n\
            [[:db/add 21 :entity/type :type/call-site] [:db/add 21 :call/caller 11] [:db/add 21 :call/callee 12]]\n\
            [[:db/add 22 :entity/type :type/call-site] [:db/add 22 :call/caller 10] [:db/add 22 :call/callee 13]]\n\
        ";

        crate::ingest::ingest_stream(&db, &edn[..], true, false, "test")
            .await
            .unwrap();

        // Depth 1, external excluded (default)
        let skel_d1 = generate_skeleton(&db, "root", 1, SkeletonFormat::Indented, false, false)
            .await
            .unwrap();
        assert!(skel_d1.contains("└── \x1b[1mroot\x1b[0m"));
        assert!(skel_d1.contains("  └── child1"));
        assert!(!skel_d1.contains("child2"));
        assert!(!skel_d1.contains("std::println"));

        // Depth 2, external included
        let skel_d2_ext = generate_skeleton(&db, "root", 2, SkeletonFormat::Indented, false, true)
            .await
            .unwrap();
        assert!(skel_d2_ext.contains("    └── child2"));
        assert!(skel_d2_ext.contains("  └── std::println"));

        db.shutdown().await.unwrap();
    }

    #[test]
    fn test_label_escaping_and_empty_edges() {
        let edges = vec![Edge {
            caller: "rust:a::Foo<\"T\">\nbar".into(),
            callee: "rust:b\\c::\"baz\"".into(),
        }];

        let mermaid = format_skeleton("root", &edges, SkeletonFormat::Mermaid, false);
        assert!(mermaid.contains("rust:a::Foo&lt;#quot;T#quot;&gt; bar"));
        assert!(mermaid.contains("rust:b\\c::#quot;baz#quot;"));

        let dot = format_skeleton("root", &edges, SkeletonFormat::Dot, false);
        assert!(dot.contains("\"rust:a::Foo<\\\"T\\\">\nbar\" -> \"rust:b\\\\c::\\\"baz\\\"\";"));

        // Empty edges should still render the isolated root node cleanly
        let empty_mermaid = format_skeleton("rust:only::root", &[], SkeletonFormat::Mermaid, false);
        assert!(empty_mermaid.contains("id_rust_only__root[\"rust:only::root\"]"));

        let empty_dot = format_skeleton("rust:only::\"root\"", &[], SkeletonFormat::Dot, false);
        assert!(empty_dot.contains("\"rust:only::\\\"root\\\"\";"));
    }

    #[tokio::test]
    async fn test_generate_skeleton_inverted_depth_zero_and_cycles() {
        let dir = tempdir().unwrap();
        let db = Arc::new(LenaDb::open(dir.path().join("skeleton_inv.db")).unwrap());

        let edn = b"\
            [[:db/add 1 :symbol/fqsn \"target\"]]\n\
            [[:db/add 2 :symbol/fqsn \"mid\"]]\n\
            [[:db/add 3 :symbol/fqsn \"caller_top\"]]\n\
            [[:db/add 4 :symbol/fqsn \"ext_caller\"] [:db/add 4 :symbol/external true]]\n\
            [[:db/add 20 :entity/type :type/call-site] [:db/add 20 :call/caller 2] [:db/add 20 :call/callee 1]]\n\
            [[:db/add 21 :entity/type :type/call-site] [:db/add 21 :call/caller 3] [:db/add 21 :call/callee 2]]\n\
            [[:db/add 22 :entity/type :type/call-site] [:db/add 22 :call/caller 1] [:db/add 22 :call/callee 2]]\n\
            [[:db/add 23 :entity/type :type/call-site] [:db/add 23 :call/caller 4] [:db/add 23 :call/callee 1]]\n\
        ";

        crate::ingest::ingest_stream(&db, &edn[..], true, false, "test")
            .await
            .unwrap();

        // Depth 0 emits only the root
        let d0 = generate_skeleton(&db, "target", 0, SkeletonFormat::Indented, true, false)
            .await
            .unwrap();
        assert_eq!(d0, "└── \x1b[1mtarget\x1b[0m");

        // Inverted (by-callee), depth 2, external excluded, cycle target <-> mid terminates cleanly
        let inv_internal =
            generate_skeleton(&db, "target", 2, SkeletonFormat::Indented, true, false)
                .await
                .unwrap();
        assert!(inv_internal.contains("└── \x1b[1mtarget\x1b[0m"));
        assert!(inv_internal.contains("  └── mid"));
        assert!(inv_internal.contains("    └── caller_top"));
        assert!(inv_internal.contains("    └── \x1b[1mtarget\x1b[0m (recursive cycle)"));
        assert!(!inv_internal.contains("ext_caller"));

        // Inverted, external included
        let inv_with_ext =
            generate_skeleton(&db, "target", 1, SkeletonFormat::Indented, true, true)
                .await
                .unwrap();
        assert!(inv_with_ext.contains("  └── mid"));
        assert!(inv_with_ext.contains("  └── ext_caller"));

        db.shutdown().await.unwrap();
    }
}
