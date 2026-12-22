// lena-core/tests/remote_integration.rs

//! End-to-end integration and Embedded-vs-Remote parity tests against an in-process `mesodb-server`.

#![cfg(feature = "remote")]

use std::{fmt::Write as _, io::Cursor, sync::Arc};

use arrow_flight::flight_service_server::FlightServiceServer;
use futures::TryStreamExt;
use lena_core::{
    arrow_decode::{collect_single_string_col, collect_string_pair_cols},
    config::PromptConfig,
    db::{LenaDb, QueryInput, QueryOptions, Value},
    docgen::{DocGenOptions, DocGraphBuilder, ir::DocGraph},
    exporter::{ExportFormat, export_prompt},
    ingest::ingest_stream,
    remote::{RemoteClient, RemoteConfig},
    schema::uir_attribute_specs,
    skeleton::{SkeletonFormat, generate_skeleton},
};
use mesodb_core::{
    config::Config as CoreConfig,
    db::MesoDb,
    schema::SchemaMap,
    transactor::{EntityRef, Fact, TxOp, TxValue},
};
use mesodb_server::{
    config::ServerConfig, flight::MesoFlightServer, routes::build_router, state::AppState,
};
use serde_json::Value as JsonValue;
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server as TonicServer;

struct TestServer {
    http_url: String,
    flight_url: String,
    db: Arc<MesoDb>,
    shutdown_tx: watch::Sender<bool>,
    http_task: JoinHandle<()>,
    grpc_task: JoinHandle<()>,
    _tempdir: TempDir,
}

async fn wait_for_shutdown(mut rx: watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            break;
        }
    }
}

impl TestServer {
    async fn start(api_key: Option<String>) -> Self {
        let tempdir = tempfile::tempdir().expect("create tempdir for mesodb-server");
        let db_path = tempdir.path().join("server.db");

        let server_config = ServerConfig {
            api_key,
            ..ServerConfig::default()
        };

        // Start with an empty SchemaMap so LenaDb::connect_remote genuinely exercises
        // POST /api/v1/schema registration.
        let db = Arc::new(
            MesoDb::open(&db_path, SchemaMap::new(), CoreConfig::default())
                .expect("open in-process MesoDb"),
        );
        let state = AppState::new(Arc::clone(&db), server_config.clone());

        let http_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral HTTP port");
        let http_addr = http_listener.local_addr().expect("read HTTP local_addr");

        let flight_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral Flight port");
        let flight_addr = flight_listener
            .local_addr()
            .expect("read Flight local_addr");
        let flight_incoming = TcpListenerStream::new(flight_listener).map_ok(|socket| {
            let _ = socket.set_nodelay(true);
            socket
        });

        let app = build_router(Arc::clone(&state));
        let flight_svc = FlightServiceServer::new(MesoFlightServer::from_state(Arc::clone(&state)))
            .max_decoding_message_size(server_config.max_body_bytes);

        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let http_rx = shutdown_rx.clone();
        let http_task = tokio::spawn(async move {
            let _ = axum::serve(http_listener, app)
                .with_graceful_shutdown(wait_for_shutdown(http_rx))
                .await;
        });

        let grpc_rx = shutdown_rx;
        let grpc_task = tokio::spawn(async move {
            let _ = TonicServer::builder()
                .tcp_nodelay(true)
                .add_service(flight_svc)
                .serve_with_incoming_shutdown(flight_incoming, wait_for_shutdown(grpc_rx))
                .await;
        });

        Self {
            http_url: format!("http://{http_addr}"),
            flight_url: format!("http://{flight_addr}"),
            db,
            shutdown_tx,
            http_task,
            grpc_task,
            _tempdir: tempdir,
        }
    }

    fn remote_config(&self, api_key: Option<String>) -> RemoteConfig {
        RemoteConfig {
            http_url: self.http_url.clone(),
            flight_url: self.flight_url.clone(),
            api_key,
            query_timeout_ms: Some(15_000),
        }
    }

    async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.http_task.await;
        let _ = self.grpc_task.await;
        self.db.shutdown().await.expect("shutdown server MesoDb");
    }
}

fn normalize_doc_graph(mut graph: DocGraph) -> JsonValue {
    graph.search_index.sort_by(|a, b| a.fqsn.cmp(&b.fqsn));
    for lang in graph.languages.values_mut() {
        for pkg in lang.packages.values_mut() {
            for module in pkg.modules.values_mut() {
                for sym in &mut module.symbols {
                    sym.neighborhood.callers.sort_by(|a, b| a.fqsn.cmp(&b.fqsn));
                    sym.neighborhood.callees.sort_by(|a, b| a.fqsn.cmp(&b.fqsn));
                    sym.neighborhood.generate_mermaid(&sym.name);
                }
            }
        }
    }
    serde_json::to_value(&graph).expect("serialize DocGraph to JSON")
}

fn sorted_json_rows(raw_json: &str) -> Vec<String> {
    let parsed: JsonValue = serde_json::from_str(raw_json).expect("valid query JSON");
    let mut rows: Vec<String> = parsed
        .as_array()
        .expect("query JSON must be an array")
        .iter()
        .map(std::string::ToString::to_string)
        .collect();
    rows.sort();
    rows
}

#[tokio::test]
async fn test_remote_connect_health_and_idempotent_schema_registration() {
    let server = TestServer::start(None).await;

    let db1 = LenaDb::connect_remote(server.remote_config(None))
        .await
        .expect("first connect_remote should succeed");
    assert!(db1.is_remote());

    // Ingest data before a second connection re-registers the UIR schema
    db1.transact_facts(vec![
        Fact {
            e: 1,
            ident: ":symbol/fqsn".into(),
            v: Value::String("rust:idempotent::check".into()),
            op: true,
            cas_old_v: None,
            valid_time: None,
        },
        Fact {
            e: 1,
            ident: ":symbol/name".into(),
            v: Value::String("check".into()),
            op: true,
            cas_old_v: None,
            valid_time: None,
        },
    ])
    .await
    .expect("transact_facts before second connect_remote");

    // Second connection must register UIR schema idempotently without orphaning existing data
    let db2 = LenaDb::connect_remote(server.remote_config(None))
        .await
        .expect("second connect_remote should be idempotent");
    assert!(db2.is_remote());

    let raw_client = RemoteClient::connect(server.remote_config(None))
        .await
        .expect("raw RemoteClient connect");
    let specs = uir_attribute_specs();
    let health_before = raw_client.health().await.expect("GET /health");
    assert_eq!(health_before.status, "ok");
    assert!(health_before.attribute_count >= specs.len());

    let newly_added = raw_client
        .register_schema(&specs)
        .await
        .expect("idempotent register_schema");
    assert_eq!(newly_added, 0);

    let health_after = raw_client
        .health()
        .await
        .expect("GET /health after idempotent schema registration");
    assert_eq!(health_after.attribute_count, health_before.attribute_count);

    // Data written prior to repeated schema registrations must remain queryable
    let batches = db2
        .query_batches(
            "[:find ?fqsn ?name :where [1 :symbol/fqsn ?fqsn] [1 :symbol/name ?name]]",
            QueryOptions::default(),
        )
        .await
        .expect("query pre-existing data after schema re-registration");
    assert_eq!(
        collect_string_pair_cols(&batches),
        vec![("rust:idempotent::check".to_string(), "check".to_string())]
    );

    db1.shutdown().await.unwrap();
    db2.shutdown().await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn test_remote_auth_rejection_and_acceptance() {
    let secret = "lena-super-secret-key".to_string();
    let server = TestServer::start(Some(secret.clone())).await;

    // 1. Missing token fails during LenaDb::connect_remote (authenticated POST /api/v1/schema)
    assert!(
        LenaDb::connect_remote(server.remote_config(None))
            .await
            .is_err(),
        "missing Bearer token must be rejected"
    );

    // 2. Wrong token fails during LenaDb::connect_remote
    assert!(
        LenaDb::connect_remote(server.remote_config(Some("wrong-token".into())))
            .await
            .is_err(),
        "wrong Bearer token must be rejected"
    );

    // 3. Raw RemoteClient with wrong token: unauthenticated /health works,
    //    but Flight do_get / do_put / do_action and REST explain / transact_ops are rejected.
    let bad_client = RemoteClient::connect(server.remote_config(Some("wrong-token".into())))
        .await
        .expect("unauthenticated GET /health succeeds during raw client connect");
    assert!(
        bad_client
            .query_batches(
                "[:find ?e :where [?e :symbol/fqsn ?f]]",
                QueryOptions::default()
            )
            .await
            .is_err(),
        "Flight do_get must reject wrong Bearer token"
    );
    assert!(
        bad_client
            .transact_facts(
                vec![Fact {
                    e: 1,
                    ident: ":symbol/name".into(),
                    v: Value::String("nope".into()),
                    op: true,
                    cas_old_v: None,
                    valid_time: None,
                }],
                None
            )
            .await
            .is_err(),
        "Flight do_put must reject wrong Bearer token"
    );
    assert!(
        bad_client.flush().await.is_err(),
        "Flight do_action must reject wrong Bearer token"
    );
    assert!(
        bad_client
            .explain(
                "[:find ?e :where [?e :symbol/fqsn ?f]]",
                QueryOptions::default()
            )
            .await
            .is_err(),
        "REST /api/v1/explain must reject wrong Bearer token"
    );
    assert!(
        bad_client
            .transact_ops(
                &[TxOp::Add {
                    e: EntityRef::Id(1),
                    ident: ":symbol/name".into(),
                    v: TxValue::Literal(Value::String("nope".into())),
                    valid_time: None,
                }],
                None
            )
            .await
            .is_err(),
        "REST /api/v1/transact must reject wrong Bearer token"
    );

    // 4. Valid Bearer token succeeds across REST and Arrow Flight
    let db = LenaDb::connect_remote(server.remote_config(Some(secret)))
        .await
        .expect("valid Bearer token must succeed");
    db.transact_facts(vec![Fact {
        e: 1,
        ident: ":symbol/name".into(),
        v: Value::String("authorized".into()),
        op: true,
        cas_old_v: None,
        valid_time: None,
    }])
    .await
    .expect("authenticated Flight do_put");

    let batches = db
        .query_batches(
            "[:find ?name :where [1 :symbol/name ?name]]",
            QueryOptions::default(),
        )
        .await
        .expect("authenticated Flight do_get");
    assert_eq!(collect_single_string_col(&batches), vec!["authorized"]);

    let plan = db
        .explain(
            "[:find ?name :where [1 :symbol/name ?name]]",
            QueryOptions::default(),
        )
        .await
        .expect("authenticated REST explain");
    assert!(!plan.is_empty());
    db.flush().await.expect("authenticated Flight do_action");

    db.shutdown().await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn test_remote_empty_flight_do_get_stream() {
    let server = TestServer::start(None).await;
    let db = LenaDb::connect_remote(server.remote_config(None))
        .await
        .unwrap();

    let query = "[:find ?fqsn :where [?e :symbol/fqsn ?fqsn]]";
    let batches = db
        .query_batches(query, QueryOptions::default())
        .await
        .expect("empty Flight stream must decode cleanly");
    assert!(batches.is_empty());

    let json = db
        .query_json_with_options(query, QueryOptions::default())
        .await
        .expect("empty JSON query must succeed");
    assert!(sorted_json_rows(&json).is_empty());

    db.shutdown().await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn test_remote_chunked_ingest_stream_over_flight_with_cross_chunk_dedup() {
    let server = TestServer::start(None).await;
    let db = Arc::new(
        LenaDb::connect_remote(server.remote_config(None))
            .await
            .unwrap(),
    );

    // 2,002 symbols * 5 facts = 10,010 facts (> MAX_CHUNK_FACTS = 10_000),
    // forcing at least two Arrow Flight `do_put` chunks.
    let symbol_count: u64 = 2_002;
    let mut edn = String::with_capacity(symbol_count as usize * 180);
    for id in 1..=symbol_count {
        let _ = writeln!(
            edn,
            "[[:db/add {id} :entity/type :type/function] [:db/add {id} :symbol/fqsn \"rust:bulk::sym_{id}\"] [:db/add {id} :symbol/name \"sym_{id}\"] [:db/add {id} :symbol/module \"bulk\"] [:db/add {id} :location/file \"src/bulk.rs\"]]"
        );
    }

    // In chunk 2, entity 999_001 collides on `:symbol/fqsn` with chunk-1 entity 1,
    // and call-site 999_002 references 999_001 as an integer literal.
    edn.push_str(
        "[[:db/add 999001 :entity/type :type/function] [:db/add 999001 :symbol/fqsn \"rust:bulk::sym_1\"] [:db/add 999001 :doc/text \"merged across flight chunks\"]]\n",
    );
    edn.push_str(
        "[[:db/add 999002 :entity/type :type/call-site] [:db/add 999002 :call/caller 2] [:db/add 999002 :call/callee 999001]]\n",
    );

    let written = ingest_stream(
        &db,
        Cursor::new(edn.into_bytes()),
        true,
        false,
        "bulk_remote",
    )
    .await
    .expect("chunked Flight ingest_stream");
    assert!(written > 10_000);

    // Merged docstring is attached to canonical entity 1
    let doc_batches = db
        .query_batches(
            "[:find ?doc :where [1 :doc/text ?doc]]",
            QueryOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        collect_single_string_col(&doc_batches),
        vec!["merged across flight chunks"]
    );

    // Call-site edge remapped 999001 -> 1 across the chunk boundary
    let edge_batches = db
        .query_batches(
            "[:find ?caller ?callee
              :where
              [?cs :entity/type :type/call-site]
              [?cs :call/caller ?c]
              [?cs :call/callee ?t]
              [?c :symbol/fqsn ?caller]
              [?t :symbol/fqsn ?callee]]",
            QueryOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        collect_string_pair_cols(&edge_batches),
        vec![(
            "rust:bulk::sym_2".to_string(),
            "rust:bulk::sym_1".to_string()
        )]
    );

    // Exactly 2,002 unique symbols exist (collision did not duplicate entity 999_001)
    let sym_batches = db
        .query_batches(
            "[:find ?fqsn :where [?e :symbol/fqsn ?fqsn]]",
            QueryOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        collect_single_string_col(&sym_batches).len(),
        symbol_count as usize
    );

    db.shutdown().await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn test_embedded_and_remote_parity_suite() {
    let embedded_dir = tempfile::tempdir().unwrap();
    let embedded_db = Arc::new(LenaDb::open(embedded_dir.path().join("embedded.db")).unwrap());

    let server = TestServer::start(Some("parity-token".into())).await;
    let remote_db = Arc::new(
        LenaDb::connect_remote(server.remote_config(Some("parity-token".into())))
            .await
            .unwrap(),
    );

    let dataset = b"\
        [[:db/add 1 :entity/type :type/function] [:db/add 1 :entity/language :lang/rust] [:db/add 1 :symbol/fqsn \"rust:app::entry\"] [:db/add 1 :symbol/name \"entry\"] [:db/add 1 :symbol/kind :kind/function] [:db/add 1 :symbol/module \"app::core\"] [:db/add 1 :location/file \"src/main.rs\"] [:db/add 1 :location/start-line 10] [:db/add 1 :code/signature \"pub fn entry()\"] [:db/add 1 :doc/text \"Application entry point\"] [:db/add 1 :code/raw \"pub fn entry() { service(); }\"]]\n\
        [[:db/add 2 :entity/type :type/function] [:db/add 2 :entity/language :lang/rust] [:db/add 2 :symbol/fqsn \"rust:app::Service::handle\"] [:db/add 2 :symbol/name \"handle\"] [:db/add 2 :symbol/kind :kind/method] [:db/add 2 :symbol/module \"app::svc\"] [:db/add 2 :symbol/container \"Service\"] [:db/add 2 :location/file \"src/svc.rs\"] [:db/add 2 :location/start-line 25] [:db/add 2 :code/signature \"fn handle(&self)\"] [:db/add 2 :doc/text \"Handles request\"] [:db/add 2 :code/raw \"fn handle(&self) { leaf(); }\"]]\n\
        [[:db/add 3 :entity/type :type/function] [:db/add 3 :entity/language :lang/python] [:db/add 3 :symbol/fqsn \"python:pkg.util::Helper.leaf\"] [:db/add 3 :symbol/name \"leaf\"] [:db/add 3 :symbol/kind :kind/method] [:db/add 3 :symbol/module \"pkg.util\"] [:db/add 3 :symbol/container \"Helper\"] [:db/add 3 :location/file \"pkg/util.py\"] [:db/add 3 :location/start-line 5] [:db/add 3 :code/raw \"def leaf(self): pass\"]]\n\
        [[:db/add 4 :entity/type :type/function] [:db/add 4 :entity/language :lang/rust] [:db/add 4 :symbol/fqsn \"rust:std::process::exit\"] [:db/add 4 :symbol/name \"exit\"] [:db/add 4 :symbol/module \"std\"] [:db/add 4 :symbol/external true]]\n\
        [[:db/add 5 :entity/type :type/function] [:db/add 5 :entity/language :lang/rust] [:db/add 5 :symbol/fqsn \"rust:app::ephemeral\"] [:db/add 5 :symbol/name \"ephemeral\"] [:db/add 5 :symbol/module \"app::tmp\"] [:db/add 5 :location/file \"src/tmp.rs\"]]\n\
        [[:db/add 10 :entity/type :type/call-site] [:db/add 10 :call/caller 1] [:db/add 10 :call/callee 2]]\n\
        [[:db/add 11 :entity/type :type/call-site] [:db/add 11 :call/caller 2] [:db/add 11 :call/callee 3]]\n\
        [[:db/add 12 :entity/type :type/call-site] [:db/add 12 :call/caller 1] [:db/add 12 :call/callee 4]]\n\
    ";

    ingest_stream(&embedded_db, &dataset[..], true, false, "parity_emb")
        .await
        .unwrap();
    ingest_stream(&remote_db, &dataset[..], true, false, "parity_rem")
        .await
        .unwrap();

    // 1. query_batches parity (including parameterized `:in` Collection)
    let in_query = "[:find ?fqsn ?name :in $ [?fqsn ...] :where [?e :symbol/fqsn ?fqsn] [?e :symbol/name ?name]]";
    let in_opts = QueryOptions {
        inputs: vec![QueryInput::Collection(vec![
            Value::String("rust:app::entry".into()),
            Value::String("python:pkg.util::Helper.leaf".into()),
        ])],
        ..Default::default()
    };
    let mut emb_pairs = collect_string_pair_cols(
        &embedded_db
            .query_batches(in_query, in_opts.clone())
            .await
            .unwrap(),
    );
    let mut rem_pairs = collect_string_pair_cols(
        &remote_db
            .query_batches(in_query, in_opts.clone())
            .await
            .unwrap(),
    );
    emb_pairs.sort();
    rem_pairs.sort();
    assert_eq!(emb_pairs, rem_pairs);
    assert_eq!(emb_pairs.len(), 2);

    // 2. query_json_with_options parity
    let emb_json = embedded_db
        .query_json_with_options(in_query, in_opts.clone())
        .await
        .unwrap();
    let rem_json = remote_db
        .query_json_with_options(in_query, in_opts)
        .await
        .unwrap();
    assert_eq!(sorted_json_rows(&emb_json), sorted_json_rows(&rem_json));

    // 3. generate_skeleton parity across formats, inversion, and external toggle
    for (format, root, invert, include_ext) in [
        (SkeletonFormat::Indented, "rust:app::entry", false, false),
        (SkeletonFormat::Indented, "rust:app::entry", false, true),
        (SkeletonFormat::Mermaid, "rust:app::entry", false, false),
        (SkeletonFormat::Dot, "rust:app::entry", false, true),
        (
            SkeletonFormat::Indented,
            "python:pkg.util::Helper.leaf",
            true,
            false,
        ),
    ] {
        let emb_skel = generate_skeleton(&embedded_db, root, 3, format, invert, include_ext)
            .await
            .unwrap();
        let rem_skel = generate_skeleton(&remote_db, root, 3, format, invert, include_ext)
            .await
            .unwrap();
        assert_eq!(emb_skel, rem_skel);
    }

    // 4. export_prompt parity across Markdown, XML, source_namespaces, external, and max_tokens
    let prompt_cfg = PromptConfig {
        depth: 2,
        include_docs: true,
        call_sites: true,
        include_source: false,
        source_namespaces: vec!["app::svc".to_string()],
        include_external: false,
        ..Default::default()
    };
    let emb_md = export_prompt(
        &embedded_db,
        "rust:app::entry",
        ExportFormat::Markdown,
        &prompt_cfg,
    )
    .await
    .unwrap();
    let rem_md = export_prompt(
        &remote_db,
        "rust:app::entry",
        ExportFormat::Markdown,
        &prompt_cfg,
    )
    .await
    .unwrap();
    assert_eq!(emb_md, rem_md);

    let ext_cfg = PromptConfig {
        depth: 1,
        include_source: true,
        include_external: true,
        ..Default::default()
    };
    let emb_xml = export_prompt(&embedded_db, "rust:app::entry", ExportFormat::Xml, &ext_cfg)
        .await
        .unwrap();
    let rem_xml = export_prompt(&remote_db, "rust:app::entry", ExportFormat::Xml, &ext_cfg)
        .await
        .unwrap();
    assert_eq!(emb_xml, rem_xml);

    // 5. DocGraphBuilder::build parity
    let make_doc_opts = || DocGenOptions {
        project_name: "ParityProj".into(),
        version: "0.3.3".into(),
        custom_css: None,
        exclude_patterns: vec!["^src/tmp\\.rs$".into()],
    };
    let emb_doc = DocGraphBuilder::new(&embedded_db, make_doc_opts())
        .build()
        .await
        .unwrap();
    let rem_doc = DocGraphBuilder::new(&remote_db, make_doc_opts())
        .build()
        .await
        .unwrap();
    assert_eq!(normalize_doc_graph(emb_doc), normalize_doc_graph(rem_doc));

    // 6. explain parity
    let explain_q = "[:find ?fqsn :where [?e :symbol/fqsn ?fqsn] (not [?e :symbol/external true])]";
    let emb_plan = embedded_db
        .explain(explain_q, QueryOptions::default())
        .await
        .unwrap();
    let rem_plan = remote_db
        .explain(explain_q, QueryOptions::default())
        .await
        .unwrap();
    assert!(!emb_plan.is_empty());
    assert_eq!(emb_plan, rem_plan);

    // 7. transact_ops parity (LookupRef + CAS)
    let ops = vec![
        TxOp::Cas {
            e: EntityRef::LookupRef(
                ":symbol/fqsn".into(),
                Box::new(Value::String("rust:app::ephemeral".into())),
            ),
            ident: ":doc/text".into(),
            old_v: None,
            new_v: Value::String("added via cas".into()),
            valid_time: None,
        },
        TxOp::Add {
            e: EntityRef::Id(5),
            ident: ":symbol/visibility".into(),
            v: TxValue::Literal(Value::Keyword(":vis/public".into())),
            valid_time: None,
        },
    ];
    embedded_db.transact_ops(ops.clone()).await.unwrap();
    remote_db.transact_ops(ops).await.unwrap();

    let cas_q = "[:find ?doc :where [5 :doc/text ?doc]]";
    assert_eq!(
        collect_single_string_col(
            &embedded_db
                .query_batches(cas_q, QueryOptions::default())
                .await
                .unwrap()
        ),
        collect_single_string_col(
            &remote_db
                .query_batches(cas_q, QueryOptions::default())
                .await
                .unwrap()
        )
    );

    // 8. flush & compact parity
    embedded_db.flush().await.unwrap();
    remote_db.flush().await.unwrap();
    embedded_db.compact().await.unwrap();
    remote_db.compact().await.unwrap();

    // 9. evict parity (entity 5 physically erased on both backends)
    embedded_db.evict(5).await.unwrap();
    remote_db.evict(5).await.unwrap();

    let evicted_q = "[:find ?fqsn :where [5 :symbol/fqsn ?fqsn]]";
    assert!(
        embedded_db
            .query_batches(evicted_q, QueryOptions::default())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        remote_db
            .query_batches(evicted_q, QueryOptions::default())
            .await
            .unwrap()
            .is_empty()
    );

    embedded_db.shutdown().await.unwrap();
    remote_db.shutdown().await.unwrap();
    server.shutdown().await;
}
