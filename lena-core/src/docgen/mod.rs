// lena-core/src/docgen/mod.rs

use anyhow::Result;
use mesodb_core::db::QueryOptions;
use std::collections::{BTreeMap, HashMap};

pub mod html;
pub mod ir;
pub mod mdbook;

use crate::{
    arrow_decode::{col_i64, col_string_or_empty, collect_string_pair_cols},
    db::LenaDb,
    docgen::ir::{
        DocGraph, DocLanguage, DocModule, DocNeighborhood, DocPackage, DocSymbol, NeighborRef,
        SearchEntry, SymbolKind,
    },
};

pub struct DocGenOptions {
    pub project_name: String,
    pub version: String,
    pub custom_css: Option<String>,
    pub exclude_patterns: Vec<String>,
}

pub struct DocGraphBuilder<'a> {
    db: &'a LenaDb,
    options: DocGenOptions,
}

impl<'a> DocGraphBuilder<'a> {
    pub fn new(db: &'a LenaDb, options: DocGenOptions) -> Self {
        Self { db, options }
    }

    pub async fn build(self) -> Result<DocGraph> {
        let raw_symbols = self.fetch_all_internal_symbols().await?;

        let mut symbols_map = HashMap::with_capacity(raw_symbols.len());
        for sym in &raw_symbols {
            symbols_map.insert(sym.fqsn.clone(), sym.clone());
        }

        let (callers_map, callees_map) = self.fetch_call_graph_edges(&symbols_map).await?;

        let mut languages: BTreeMap<String, DocLanguage> = BTreeMap::new();
        let mut search_index: Vec<SearchEntry> = Vec::new();

        let excludes: Vec<regex::Regex> = self
            .options
            .exclude_patterns
            .iter()
            .filter_map(|p| regex::Regex::new(p).ok())
            .collect();

        for raw in raw_symbols {
            if excludes.iter().any(|re| re.is_match(&raw.file_path)) {
                continue;
            }

            let fqsn = raw.fqsn.clone();
            let callers = callers_map.get(&fqsn).cloned().unwrap_or_default();
            let callees = callees_map.get(&fqsn).cloned().unwrap_or_default();

            let display_name = if let Some(c) = &raw.container {
                match raw.language.to_lowercase().as_str() {
                    "go" | "java" | "javascript" | "python" | "c#" | "typescript" => {
                        format!("{c}.{}", raw.name)
                    }
                    _ => format!("{c}::{}", raw.name),
                }
            } else {
                raw.name.clone()
            };

            let mut neighborhood = DocNeighborhood {
                callers,
                callees,
                mermaid_chart: None,
            };
            neighborhood.generate_mermaid(&display_name);

            let summary = raw
                .docstring
                .as_ref()
                .map(|d| d.lines().next().unwrap_or("").trim().to_string())
                .unwrap_or_default();

            let doc_symbol = DocSymbol {
                fqsn: raw.fqsn.clone(),
                name: display_name.clone(),
                kind: raw.kind,
                signature: raw.signature,
                docstring: raw.docstring,
                file_path: raw.file_path.clone(),
                line: raw.line,
                container: raw.container.clone(),
                submodule: raw.submodule.clone(),
                neighborhood,
            };

            let lang_entry = languages
                .entry(raw.language.clone())
                .or_insert_with(|| DocLanguage {
                    name: raw.language.clone(),
                    packages: BTreeMap::new(),
                });

            let pkg_entry = lang_entry
                .packages
                .entry(raw.package.clone())
                .or_insert_with(|| DocPackage {
                    name: raw.package.clone(),
                    language: raw.language.clone(),
                    modules: BTreeMap::new(),
                });

            let mod_entry = pkg_entry
                .modules
                .entry(raw.module.clone())
                .or_insert_with(|| DocModule {
                    name: raw.module.clone(),
                    namespace: raw.module.clone(),
                    path: raw.file_path.clone(),
                    docstring: None,
                    symbols: Vec::new(),
                });

            let href = format!(
                "{}/{}/{}.html#{}",
                raw.language, raw.package, raw.module, raw.name
            );

            search_index.push(SearchEntry {
                fqsn: raw.fqsn,
                name: display_name,
                kind: format!("{:?}", raw.kind),
                module: raw.module,
                summary,
                href,
            });

            mod_entry.symbols.push(doc_symbol);
        }

        for lang in languages.values_mut() {
            for pkg in lang.packages.values_mut() {
                for module in pkg.modules.values_mut() {
                    module.symbols.sort_by(|a, b| {
                        a.kind
                            .cmp(&b.kind)
                            .then_with(|| a.line.cmp(&b.line))
                            .then_with(|| a.name.cmp(&b.name))
                    });
                }
            }
        }

        Ok(DocGraph {
            project_name: self.options.project_name,
            version: self.options.version,
            languages,
            search_index,
        })
    }

    async fn fetch_all_internal_symbols(&self) -> Result<Vec<RawSymbol>> {
        let query =
            "[:find ?fqsn ?name ?kind ?lang ?sig ?doc ?file ?line ?module ?submod ?container
                      :where
                      [?e :symbol/fqsn ?fqsn]
                      (not [?e :symbol/external true])
                      [(get-else $ ?e :symbol/name \"\") ?name]
                      [(get-else $ ?e :symbol/kind :kind/unknown) ?kind]
                      [(get-else $ ?e :entity/language :lang/generic) ?lang]
                      [(get-else $ ?e :code/signature \"\") ?sig]
                      [(get-else $ ?e :doc/text \"\") ?doc]
                      [(get-else $ ?e :location/file \"\") ?file]
                      [(get-else $ ?e :location/start-line 0) ?line]
                      [(get-else $ ?e :symbol/module \"\") ?module]
                      [(get-else $ ?e :symbol/submodule \"\") ?submod]
                      [(get-else $ ?e :symbol/container \"\") ?container]]";

        let batches = self
            .db
            .query_batches(query, QueryOptions::default())
            .await?;

        let mut symbols = Vec::new();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                let fqsn = col_string_or_empty(batch, 0, row);
                let name = col_string_or_empty(batch, 1, row);
                if fqsn.is_empty() || name.is_empty() {
                    continue;
                }

                let kind_str = col_string_or_empty(batch, 2, row)
                    .replace(":type/", "")
                    .replace(":kind/", "")
                    .replace(':', "");

                let raw_lang = col_string_or_empty(batch, 3, row);
                let language = raw_lang
                    .trim_start_matches(":lang/")
                    .trim_start_matches(':')
                    .to_string();

                let sig_raw = col_string_or_empty(batch, 4, row);
                let signature = if sig_raw.is_empty() {
                    None
                } else {
                    Some(sig_raw.replace("\\n", "\n"))
                };

                let doc_raw = col_string_or_empty(batch, 5, row);
                let docstring = if doc_raw.is_empty() {
                    None
                } else {
                    Some(doc_raw.replace("\\n", "\n"))
                };

                let file_path = col_string_or_empty(batch, 6, row);
                let line = col_i64(batch, 7, row)
                    .filter(|&l| l > 0)
                    .map(|l| l as usize);

                let module = col_string_or_empty(batch, 8, row);

                let submod_raw = col_string_or_empty(batch, 9, row);
                let submodule = if submod_raw.is_empty() {
                    None
                } else {
                    Some(submod_raw)
                };

                let cont_raw = col_string_or_empty(batch, 10, row);
                let container = if cont_raw.is_empty() {
                    None
                } else {
                    Some(cont_raw)
                };

                let mut package = module.split("::").next().unwrap_or(&module).to_string();
                if package == module {
                    package = module.split('/').next().unwrap_or(&module).to_string();
                }
                if package == module {
                    package = module.split('.').next().unwrap_or(&module).to_string();
                }
                if package.is_empty() {
                    package = "root".to_string();
                }

                symbols.push(RawSymbol {
                    fqsn,
                    name,
                    kind: SymbolKind::from_kind_str(&kind_str),
                    signature,
                    docstring,
                    file_path,
                    line,
                    language: if language.is_empty() {
                        "generic".to_string()
                    } else {
                        language
                    },
                    package,
                    module: if module.is_empty() {
                        "root".to_string()
                    } else {
                        module
                    },
                    submodule,
                    container,
                });
            }
        }

        Ok(symbols)
    }

    async fn fetch_call_graph_edges(
        &self,
        symbols_map: &HashMap<String, RawSymbol>,
    ) -> Result<(
        HashMap<String, Vec<NeighborRef>>,
        HashMap<String, Vec<NeighborRef>>,
    )> {
        let query = "[:find ?caller_fqsn ?callee_fqsn
                      :where
                      [?c :entity/type :type/call-site]
                      [?c :call/caller ?caller_eid]
                      [?c :call/callee ?callee_eid]
                      [?caller_eid :symbol/fqsn ?caller_fqsn]
                      [?callee_eid :symbol/fqsn ?callee_fqsn]
                      (not [?caller_eid :symbol/external true])
                      (not [?callee_eid :symbol/external true])]";

        let batches = self
            .db
            .query_batches(query, QueryOptions::default())
            .await?;

        let mut callers_map: HashMap<String, Vec<NeighborRef>> = HashMap::new();
        let mut callees_map: HashMap<String, Vec<NeighborRef>> = HashMap::new();

        for (caller_fqsn, callee_fqsn) in collect_string_pair_cols(&batches) {
            let caller_sym = symbols_map.get(&caller_fqsn);
            let callee_sym = symbols_map.get(&callee_fqsn);

            let caller_name = caller_sym
                .map(|s| {
                    if let Some(c) = &s.container {
                        format!("{c}::{}", s.name)
                    } else {
                        s.name.clone()
                    }
                })
                .unwrap_or_else(|| caller_fqsn.clone());
            let caller_file = caller_sym.map(|s| s.file_path.clone()).unwrap_or_default();

            let callee_name = callee_sym
                .map(|s| {
                    if let Some(c) = &s.container {
                        format!("{c}::{}", s.name)
                    } else {
                        s.name.clone()
                    }
                })
                .unwrap_or_else(|| callee_fqsn.clone());
            let callee_file = callee_sym.map(|s| s.file_path.clone()).unwrap_or_default();

            callers_map
                .entry(callee_fqsn.clone())
                .or_default()
                .push(NeighborRef {
                    fqsn: caller_fqsn.clone(),
                    name: caller_name,
                    file_path: caller_file,
                });

            callees_map
                .entry(caller_fqsn)
                .or_default()
                .push(NeighborRef {
                    fqsn: callee_fqsn,
                    name: callee_name,
                    file_path: callee_file,
                });
        }

        Ok((callers_map, callees_map))
    }
}

#[derive(Clone)]
struct RawSymbol {
    fqsn: String,
    name: String,
    kind: SymbolKind,
    signature: Option<String>,
    docstring: Option<String>,
    file_path: String,
    line: Option<usize>,
    language: String,
    package: String,
    module: String,
    submodule: Option<String>,
    container: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesodb_core::{transactor::Fact, types::Value as MesoValue};
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_docgraph_builder_extraction_and_external_exclusion() {
        let dir = tempdir().unwrap();
        let db = LenaDb::open(dir.path().join("docgen.db")).unwrap();

        db.transact_facts(vec![
            Fact {
                e: 1,
                ident: ":symbol/fqsn".into(),
                v: MesoValue::String("rust:crate::func".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 1,
                ident: ":symbol/name".into(),
                v: MesoValue::String("func".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 1,
                ident: ":entity/language".into(),
                v: MesoValue::Keyword(":lang/rust".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 1,
                ident: ":symbol/module".into(),
                v: MesoValue::String("core".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 1,
                ident: ":symbol/container".into(),
                v: MesoValue::String("MyStruct".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 1,
                ident: ":location/file".into(),
                v: MesoValue::String("src/lib.rs".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            // External stub + edge
            Fact {
                e: 2,
                ident: ":symbol/fqsn".into(),
                v: MesoValue::String("rust:std::process::exit".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 2,
                ident: ":symbol/name".into(),
                v: MesoValue::String("exit".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 2,
                ident: ":symbol/external".into(),
                v: MesoValue::Boolean(true),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 3,
                ident: ":entity/type".into(),
                v: MesoValue::Keyword(":type/call-site".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 3,
                ident: ":call/caller".into(),
                v: MesoValue::Ref(1),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 3,
                ident: ":call/callee".into(),
                v: MesoValue::Ref(2),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
        ])
        .await
        .unwrap();

        let options = DocGenOptions {
            project_name: "TestProject".into(),
            version: "1.0.0".into(),
            custom_css: None,
            exclude_patterns: Vec::new(),
        };

        let graph = DocGraphBuilder::new(&db, options).build().await.unwrap();
        let rust_lang = graph.languages.get("rust").unwrap();
        let module = rust_lang
            .packages
            .get("core")
            .unwrap()
            .modules
            .get("core")
            .unwrap();
        let symbol = &module.symbols[0];

        assert_eq!(symbol.name, "MyStruct::func");
        assert!(symbol.neighborhood.callees.is_empty());
        assert_eq!(graph.search_index.len(), 1);

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_docgraph_container_display_names_internal_edges_and_excludes() {
        let dir = tempdir().unwrap();
        let db = LenaDb::open(dir.path().join("docgen_langs.db")).unwrap();
        let f = |e, ident: &str, v| Fact {
            e,
            ident: ident.into(),
            v,
            op: true,
            cas_old_v: None,
            valid_time: None,
        };

        db.transact_facts(vec![
            // Rust container -> MyStruct::run
            f(
                1,
                ":symbol/fqsn",
                MesoValue::String("rust:core::MyStruct::run".into()),
            ),
            f(1, ":symbol/name", MesoValue::String("run".into())),
            f(
                1,
                ":entity/language",
                MesoValue::Keyword(":lang/rust".into()),
            ),
            f(1, ":symbol/module", MesoValue::String("core".into())),
            f(1, ":symbol/container", MesoValue::String("MyStruct".into())),
            f(1, ":location/file", MesoValue::String("src/core.rs".into())),
            // Python container -> Worker.process
            f(
                2,
                ":symbol/fqsn",
                MesoValue::String("python:pkg.worker::Worker.process".into()),
            ),
            f(2, ":symbol/name", MesoValue::String("process".into())),
            f(
                2,
                ":entity/language",
                MesoValue::Keyword(":lang/python".into()),
            ),
            f(2, ":symbol/module", MesoValue::String("pkg.worker".into())),
            f(2, ":symbol/container", MesoValue::String("Worker".into())),
            f(
                2,
                ":location/file",
                MesoValue::String("pkg/worker.py".into()),
            ),
            // Excluded internal file
            f(
                3,
                ":symbol/fqsn",
                MesoValue::String("rust:gen::auto_fn".into()),
            ),
            f(3, ":symbol/name", MesoValue::String("auto_fn".into())),
            f(
                3,
                ":entity/language",
                MesoValue::Keyword(":lang/rust".into()),
            ),
            f(
                3,
                ":location/file",
                MesoValue::String("generated/stub.rs".into()),
            ),
            // External caller calling internal symbol 1
            f(
                4,
                ":symbol/fqsn",
                MesoValue::String("rust:ext::caller".into()),
            ),
            f(4, ":symbol/name", MesoValue::String("caller".into())),
            f(4, ":symbol/external", MesoValue::Boolean(true)),
            // Internal call 1 -> 2
            f(
                10,
                ":entity/type",
                MesoValue::Keyword(":type/call-site".into()),
            ),
            f(10, ":call/caller", MesoValue::Ref(1)),
            f(10, ":call/callee", MesoValue::Ref(2)),
            // External call 4 -> 1 (must be filtered out)
            f(
                11,
                ":entity/type",
                MesoValue::Keyword(":type/call-site".into()),
            ),
            f(11, ":call/caller", MesoValue::Ref(4)),
            f(11, ":call/callee", MesoValue::Ref(1)),
        ])
        .await
        .unwrap();

        let graph = DocGraphBuilder::new(
            &db,
            DocGenOptions {
                project_name: "MultiLang".into(),
                version: "0.1.0".into(),
                custom_css: None,
                exclude_patterns: vec!["^generated/".into()],
            },
        )
        .build()
        .await
        .unwrap();

        let rust_sym = &graph.languages["rust"].packages["core"].modules["core"].symbols[0];
        assert_eq!(rust_sym.name, "MyStruct::run");
        assert!(
            rust_sym.neighborhood.callers.is_empty(),
            "External caller edge must be excluded"
        );
        assert_eq!(rust_sym.neighborhood.callees.len(), 1);
        assert_eq!(
            rust_sym.neighborhood.callees[0].fqsn,
            "python:pkg.worker::Worker.process"
        );

        let py_sym = &graph.languages["python"].packages["pkg"].modules["pkg.worker"].symbols[0];
        assert_eq!(py_sym.name, "Worker.process");
        assert_eq!(py_sym.neighborhood.callers.len(), 1);
        assert_eq!(
            py_sym.neighborhood.callers[0].fqsn,
            "rust:core::MyStruct::run"
        );

        assert_eq!(graph.search_index.len(), 2);
        assert!(!graph.search_index.iter().any(|s| s.name == "auto_fn"));
        assert!(!graph.search_index.iter().any(|s| s.name == "caller"));

        db.shutdown().await.unwrap();
    }
}
