// lena-core/src/remote.rs

//! Remote MesoDB client using hybrid REST (control plane) + Apache Arrow Flight (data plane).
//!
//! Compiled only when the opt-in `remote` Cargo feature is enabled.

use std::{collections::HashMap, fmt::Write as _, time::Duration};

use arrow::record_batch::RecordBatch;
use arrow_flight::{
    Action, Ticket, decode::FlightRecordBatchStream, encode::FlightDataEncoderBuilder,
    error::FlightError, flight_service_client::FlightServiceClient,
};
use futures::{StreamExt, TryStreamExt};
use mesodb_core::{
    db::{AttributeSpec, QueryInput, QueryOptions},
    schema::{Cardinality, UniqueMode, ValueType},
    transactor::{EntityRef, Fact, TxOp, TxValue},
    types::{Value, format_decimal},
    wire::WireBatchBuilder,
};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use tonic::{
    Request,
    metadata::MetadataValue,
    transport::{Channel, Endpoint},
};

use crate::db::DbError;

/// Defensive client-side gRPC decoding ceiling (aligned with MesoDB's 32 MiB default).
const MAX_FLIGHT_DECODING_BYTES: usize = 32 * 1024 * 1024;

/// Default connection timeout when establishing HTTP and gRPC channels.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Connection settings for a remote `mesodb-server` instance.
#[derive(Debug, Clone)]
pub struct RemoteConfig {
    /// Base URL for the REST control plane (e.g. `http://127.0.0.1:8080`).
    pub http_url: String,
    /// Base URL for the Arrow Flight gRPC data plane (e.g. `http://127.0.0.1:50051`).
    pub flight_url: String,
    /// Optional Bearer API key applied to both HTTP and Flight requests.
    pub api_key: Option<String>,
    /// Optional per-query timeout in milliseconds forwarded in Flight/REST requests.
    pub query_timeout_ms: Option<u64>,
}

/// Response returned by `GET /health` and `GET /ready`.
#[derive(Debug, Clone, Deserialize)]
pub struct HealthStatus {
    pub status: String,
    pub last_tx_id: u64,
    pub attribute_count: usize,
}

/// Response returned by `POST /api/v1/transact`.
#[derive(Debug, Clone, Deserialize)]
pub struct RemoteTxReport {
    pub tx_id: u64,
    pub tx_time: i64,
    pub datom_count: usize,
    #[serde(default)]
    pub tempids: HashMap<String, u64>,
}

#[derive(Debug, Serialize)]
struct FlightTicketPayload {
    query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    as_of: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    as_of_tx: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    as_of_tx_time: Option<i64>,
    history: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    rules: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    inputs: Vec<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ExplainResponse {
    plan: String,
}

#[derive(Debug, Deserialize)]
struct SchemaResponse {
    attributes_added: usize,
}

/// Lock-free remote client for `mesodb-server` v0.3.3+.
#[derive(Clone)]
pub struct RemoteClient {
    http_url: String,
    http: reqwest::Client,
    flight: FlightServiceClient<Channel>,
    api_key: Option<String>,
    query_timeout_ms: Option<u64>,
}

impl RemoteClient {
    /// Connects to the remote `mesodb-server` and verifies liveness via `GET /health`.
    pub async fn connect(config: RemoteConfig) -> Result<Self, DbError> {
        let http_url = config.http_url.trim_end_matches('/').to_string();

        let http = reqwest::Client::builder()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .build()
            .map_err(|e| DbError::Remote(format!("Failed to build HTTP client: {e}")))?;

        let channel = Endpoint::from_shared(config.flight_url.clone())
            .map_err(|e| {
                DbError::Remote(format!("Invalid Flight URL '{}': {e}", config.flight_url))
            })?
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .connect()
            .await
            .map_err(|e| {
                DbError::Remote(format!(
                    "Failed to connect to Arrow Flight endpoint '{}': {e}",
                    config.flight_url
                ))
            })?;

        let flight =
            FlightServiceClient::new(channel).max_decoding_message_size(MAX_FLIGHT_DECODING_BYTES);

        let client = Self {
            http_url,
            http,
            flight,
            api_key: config.api_key,
            query_timeout_ms: config.query_timeout_ms,
        };

        let _ = client.health().await?;
        Ok(client)
    }

    /// Calls unauthenticated `GET /health`.
    pub async fn health(&self) -> Result<HealthStatus, DbError> {
        let url = format!("{}/health", self.http_url);
        let resp = self
            .http
            .get(&url)
            .header(ACCEPT, "application/json")
            .send()
            .await
            .map_err(|e| DbError::Remote(format!("Health check failed for '{url}': {e}")))?;

        Self::decode_json_response(resp, "GET /health").await
    }

    /// Registers schema attributes on the remote server via `POST /api/v1/schema`.
    pub async fn register_schema(&self, specs: &[AttributeSpec]) -> Result<usize, DbError> {
        if specs.is_empty() {
            return Ok(0);
        }

        let attrs: Vec<JsonValue> = specs.iter().map(encode_attribute_spec).collect();
        let body = json!({ "attributes": attrs });

        let url = format!("{}/api/v1/schema", self.http_url);
        let resp = self
            .apply_http_auth(self.http.post(&url))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| DbError::Remote(format!("POST /api/v1/schema failed: {e}")))?;

        let parsed: SchemaResponse =
            Self::decode_json_response(resp, "POST /api/v1/schema").await?;
        Ok(parsed.attributes_added)
    }

    /// Executes a Datalog query directly over Arrow Flight `do_get` (skipping `get_flight_info`).
    ///
    /// Empty result sets return `Ok(Vec::new())`.
    pub async fn query_batches(
        &self,
        query: &str,
        options: QueryOptions,
    ) -> Result<Vec<RecordBatch>, DbError> {
        let ticket_bytes = build_flight_ticket_bytes(query, &options, self.query_timeout_ms)?;
        let req = self.build_flight_request(Ticket::new(ticket_bytes))?;

        let mut client = self.flight.clone();
        let response = client
            .do_get(req)
            .await
            .map_err(|status| DbError::Remote(format!("Flight do_get failed: {status}")))?;

        let flight_stream = response
            .into_inner()
            .map_err(|status| FlightError::Tonic(Box::new(status)));

        let mut batch_stream = FlightRecordBatchStream::new_from_flight_data(flight_stream);
        let mut batches = Vec::new();

        while let Some(item) = batch_stream.next().await {
            let batch = item.map_err(|e| {
                DbError::Remote(format!("Failed to decode Arrow Flight batch: {e}"))
            })?;
            if batch.num_rows() > 0 {
                batches.push(batch);
            }
        }

        Ok(batches)
    }

    /// Streams a bounded chunk of concrete `Fact`s atomically over Arrow Flight `do_put`
    /// using `mesodb_core::wire::WireBatchBuilder`.
    ///
    /// Returns `(tx_id, facts_sent)`.
    pub async fn transact_facts(
        &self,
        facts: Vec<Fact>,
        tx_time: Option<i64>,
    ) -> Result<(u64, usize), DbError> {
        let count = facts.len();
        if count == 0 {
            return Ok((0, 0));
        }

        let mut builder = WireBatchBuilder::new(count);
        for fact in &facts {
            builder.append(fact).map_err(|e| {
                DbError::Remote(format!("Failed to append fact to Arrow wire batch: {e}"))
            })?;
        }
        let batch = builder
            .finish()
            .map_err(|e| DbError::Remote(format!("Failed to build Arrow wire batch: {e}")))?;
        let schema = batch.schema();

        let batch_stream = futures::stream::iter([Ok::<RecordBatch, FlightError>(batch)]);
        let frames: Vec<_> = FlightDataEncoderBuilder::new()
            .with_schema(schema)
            .build(batch_stream)
            .try_collect()
            .await
            .map_err(|e| DbError::Remote(format!("Failed to encode Flight frames: {e}")))?;

        let mut req = self.build_flight_request(futures::stream::iter(frames))?;
        if let Some(ts) = tx_time {
            let val = MetadataValue::try_from(ts.to_string()).map_err(|e| {
                DbError::Remote(format!("Invalid x-mesodb-tx-time header value: {e}"))
            })?;
            req.metadata_mut().insert("x-mesodb-tx-time", val);
        }

        let mut client = self.flight.clone();
        let response = client
            .do_put(req)
            .await
            .map_err(|status| DbError::Remote(format!("Flight do_put failed: {status}")))?;

        let mut result_stream = response.into_inner();
        let tx_id = match result_stream.next().await {
            Some(Ok(put_res)) => {
                let bytes: [u8; 8] = put_res.app_metadata.as_ref().try_into().map_err(|_| {
                    DbError::Remote(format!(
                        "Unexpected PutResult.app_metadata length: expected 8 bytes, got {}",
                        put_res.app_metadata.len()
                    ))
                })?;
                u64::from_be_bytes(bytes)
            }
            Some(Err(status)) => {
                return Err(DbError::Remote(format!(
                    "Flight do_put response error: {status}"
                )));
            }
            None => 0,
        };

        Ok((tx_id, count))
    }

    /// Executes expressive `TxOp`s over REST `POST /api/v1/transact`.
    pub async fn transact_ops(
        &self,
        ops: &[TxOp],
        tx_time: Option<i64>,
    ) -> Result<RemoteTxReport, DbError> {
        let mut encoded_ops = Vec::with_capacity(ops.len());
        for op in ops {
            encoded_ops.push(encode_tx_op(op)?);
        }

        let mut body = json!({ "ops": encoded_ops });
        if let Some(ts) = tx_time {
            body["tx_time"] = json!(ts);
        }

        let url = format!("{}/api/v1/transact", self.http_url);
        let resp = self
            .apply_http_auth(self.http.post(&url))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| DbError::Remote(format!("POST /api/v1/transact failed: {e}")))?;

        Self::decode_json_response(resp, "POST /api/v1/transact").await
    }

    /// Retrieves the query planner explanation over REST `POST /api/v1/explain`.
    pub async fn explain(&self, query: &str, options: QueryOptions) -> Result<String, DbError> {
        let payload = build_flight_ticket_payload(query, &options, self.query_timeout_ms)?;

        let url = format!("{}/api/v1/explain", self.http_url);
        let resp = self
            .apply_http_auth(self.http.post(&url))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .json(&payload)
            .send()
            .await
            .map_err(|e| DbError::Remote(format!("POST /api/v1/explain failed: {e}")))?;

        let parsed: ExplainResponse =
            Self::decode_json_response(resp, "POST /api/v1/explain").await?;
        Ok(parsed.plan)
    }

    /// Triggers a remote `flush` via Arrow Flight `do_action`.
    pub async fn flush(&self) -> Result<(), DbError> {
        self.run_action("flush", Vec::new()).await
    }

    /// Triggers a remote `compact` via Arrow Flight `do_action`.
    pub async fn compact(&self) -> Result<(), DbError> {
        self.run_action("compact", Vec::new()).await
    }

    /// Physically erases an `EntityId` across all remote storage tiers via Flight `do_action`.
    pub async fn evict(&self, entity_id: u64) -> Result<(), DbError> {
        self.run_action("evict", entity_id.to_string().into_bytes())
            .await
    }

    async fn run_action(&self, action_type: &str, body: Vec<u8>) -> Result<(), DbError> {
        let action = Action {
            r#type: action_type.to_string(),
            body: body.into(),
        };
        let req = self.build_flight_request(action)?;

        let mut client = self.flight.clone();
        let response = client.do_action(req).await.map_err(|status| {
            DbError::Remote(format!(
                "Flight do_action('{action_type}') failed: {status}"
            ))
        })?;

        let mut stream = response.into_inner();
        while let Some(item) = stream.next().await {
            item.map_err(|status| {
                DbError::Remote(format!(
                    "Flight do_action('{action_type}') stream error: {status}"
                ))
            })?;
        }

        Ok(())
    }

    fn apply_http_auth(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(ref key) = self.api_key {
            builder.header(AUTHORIZATION, format!("Bearer {key}"))
        } else {
            builder
        }
    }

    fn build_flight_request<T>(&self, payload: T) -> Result<Request<T>, DbError> {
        let mut req = Request::new(payload);
        if let Some(ref key) = self.api_key {
            let val = MetadataValue::try_from(format!("Bearer {key}")).map_err(|e| {
                DbError::Remote(format!(
                    "API key contains invalid gRPC metadata characters: {e}"
                ))
            })?;
            req.metadata_mut().insert("authorization", val);
        }
        Ok(req)
    }

    async fn decode_json_response<T: serde::de::DeserializeOwned>(
        resp: reqwest::Response,
        endpoint: &str,
    ) -> Result<T, DbError> {
        let status = resp.status();
        let text = resp.text().await.map_err(|e| {
            DbError::Remote(format!("{endpoint}: failed reading response body: {e}"))
        })?;

        if !status.is_success() {
            return Err(DbError::Remote(format!(
                "{endpoint} returned {status}: {text}"
            )));
        }

        serde_json::from_str(&text).map_err(|e| {
            DbError::Remote(format!(
                "{endpoint}: invalid JSON response: {e} | body: {text}"
            ))
        })
    }
}

fn build_flight_ticket_payload(
    query: &str,
    options: &QueryOptions,
    default_timeout_ms: Option<u64>,
) -> Result<FlightTicketPayload, DbError> {
    let mut inputs = Vec::with_capacity(options.inputs.len());
    for inp in &options.inputs {
        inputs.push(encode_query_input(inp)?);
    }

    Ok(FlightTicketPayload {
        query: query.to_string(),
        as_of: options.as_of,
        as_of_tx: options.as_of_tx,
        as_of_tx_time: options.as_of_tx_time,
        history: options.history,
        rules: options.rules.clone(),
        inputs,
        timeout_ms: default_timeout_ms,
    })
}

fn build_flight_ticket_bytes(
    query: &str,
    options: &QueryOptions,
    default_timeout_ms: Option<u64>,
) -> Result<Vec<u8>, DbError> {
    let payload = build_flight_ticket_payload(query, options, default_timeout_ms)?;
    serde_json::to_vec(&payload)
        .map_err(|e| DbError::Remote(format!("Failed to serialize Flight query ticket: {e}")))
}

fn encode_query_input(input: &QueryInput) -> Result<JsonValue, DbError> {
    match input {
        QueryInput::Scalar(v) => Ok(json!({ "$scalar": encode_json_value(v)? })),
        QueryInput::Collection(vals) => {
            let mut items = Vec::with_capacity(vals.len());
            for v in vals {
                items.push(encode_json_value(v)?);
            }
            Ok(json!({ "$collection": items }))
        }
        QueryInput::Tuple(vals) => {
            let mut items = Vec::with_capacity(vals.len());
            for v in vals {
                items.push(encode_json_value(v)?);
            }
            Ok(json!({ "$tuple": items }))
        }
        QueryInput::Relation(rows) => {
            let mut encoded_rows = Vec::with_capacity(rows.len());
            for row in rows {
                let mut tuple = Vec::with_capacity(row.len());
                for cell in row {
                    tuple.push(encode_json_value(cell)?);
                }
                encoded_rows.push(JsonValue::Array(tuple));
            }
            Ok(json!({ "$relation": encoded_rows }))
        }
        QueryInput::Rules(rules) => Ok(json!({ "$rules": rules })),
        QueryInput::Database(_) => Err(DbError::Remote(
            "QueryInput::Database (local WorldView) cannot be serialized over remote Flight/REST"
                .to_string(),
        )),
    }
}

/// Always wraps `Value::Ref(id)` as `{"$ref": id}` so `u64` EntityIds stay homogeneous
/// inside `$collection` / `$relation` inputs.
fn encode_json_value(val: &Value) -> Result<JsonValue, DbError> {
    match val {
        Value::Boolean(b) => Ok(JsonValue::Bool(*b)),
        Value::Int64(i) => Ok(json!(i)),
        Value::Float64(f) => serde_json::Number::from_f64(*f)
            .map(JsonValue::Number)
            .ok_or_else(|| {
                DbError::Remote(format!(
                    "Cannot serialize non-finite Float64 value '{f}' to JSON"
                ))
            }),
        Value::String(s) => Ok(JsonValue::String(s.clone())),
        Value::Ref(id) => Ok(json!({ "$ref": id })),
        Value::Keyword(kw) => Ok(json!({ "$keyword": kw })),
        Value::Timestamp(us) => Ok(json!({ "$timestamp": us })),
        Value::Uuid(bytes) => {
            let uuid_str = format!(
                "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                bytes[0],
                bytes[1],
                bytes[2],
                bytes[3],
                bytes[4],
                bytes[5],
                bytes[6],
                bytes[7],
                bytes[8],
                bytes[9],
                bytes[10],
                bytes[11],
                bytes[12],
                bytes[13],
                bytes[14],
                bytes[15]
            );
            Ok(json!({ "$uuid": uuid_str }))
        }
        Value::Decimal { mantissa, scale } => {
            Ok(json!({ "$decimal": format_decimal(*mantissa, *scale) }))
        }
        Value::Bytes(bytes) => {
            let mut hex = String::with_capacity(bytes.len() * 2);
            for b in bytes {
                let _ = write!(hex, "{b:02x}");
            }
            Ok(json!({ "$bytes": hex }))
        }
        Value::List(items) => {
            let mut arr = Vec::with_capacity(items.len());
            for item in items {
                arr.push(encode_json_value(item)?);
            }
            Ok(JsonValue::Array(arr))
        }
    }
}

fn encode_entity_ref(eref: &EntityRef) -> Result<JsonValue, DbError> {
    match eref {
        EntityRef::Id(id) => Ok(json!(id)),
        EntityRef::TempId(tid) => Ok(json!(tid)),
        EntityRef::LookupRef(attr, val) => Ok(json!([attr, encode_json_value(val)?])),
    }
}

fn encode_tx_value(val: &TxValue) -> Result<JsonValue, DbError> {
    match val {
        TxValue::Literal(v) => encode_json_value(v),
        TxValue::Ref(eref) => Ok(json!({ "$ref": encode_entity_ref(eref)? })),
    }
}

fn encode_tx_op(op: &TxOp) -> Result<JsonValue, DbError> {
    match op {
        TxOp::Add {
            e,
            ident,
            v,
            valid_time,
        } => {
            let mut obj = json!({
                "op": "add",
                "e": encode_entity_ref(e)?,
                "ident": ident,
                "v": encode_tx_value(v)?,
            });
            if let Some(vt) = valid_time {
                obj["valid_time"] = json!(vt);
            }
            Ok(obj)
        }
        TxOp::Retract {
            e,
            ident,
            v,
            valid_time,
        } => {
            let mut obj = json!({
                "op": "retract",
                "e": encode_entity_ref(e)?,
                "ident": ident,
                "v": encode_tx_value(v)?,
            });
            if let Some(vt) = valid_time {
                obj["valid_time"] = json!(vt);
            }
            Ok(obj)
        }
        TxOp::Cas {
            e,
            ident,
            old_v,
            new_v,
            valid_time,
        } => {
            let old_json = match old_v {
                Some(v) => encode_json_value(v)?,
                None => JsonValue::Null,
            };
            let mut obj = json!({
                "op": "cas",
                "e": encode_entity_ref(e)?,
                "ident": ident,
                "old_v": old_json,
                "new_v": encode_json_value(new_v)?,
            });
            if let Some(vt) = valid_time {
                obj["valid_time"] = json!(vt);
            }
            Ok(obj)
        }
        TxOp::RetractEntity { e, valid_time } => {
            let mut obj = json!({
                "op": "retract_entity",
                "e": encode_entity_ref(e)?,
            });
            if let Some(vt) = valid_time {
                obj["valid_time"] = json!(vt);
            }
            Ok(obj)
        }
        TxOp::RetractRange {
            e,
            ident,
            valid_from,
            valid_to,
        } => Ok(json!({
            "op": "retract_range",
            "e": encode_entity_ref(e)?,
            "ident": ident,
            "valid_from": valid_from,
            "valid_to": valid_to,
        })),
    }
}

fn encode_attribute_spec(spec: &AttributeSpec) -> JsonValue {
    let value_type = match spec.value_type {
        ValueType::Boolean => "boolean",
        ValueType::Int64 => "int64",
        ValueType::Float64 => "float64",
        ValueType::String => "string",
        ValueType::Ref => "ref",
        ValueType::Timestamp => "timestamp",
        ValueType::Uuid => "uuid",
        ValueType::Keyword => "keyword",
        ValueType::Decimal => "decimal",
        ValueType::Bytes => "bytes",
    };

    let cardinality = match spec.cardinality {
        Cardinality::One => "one",
        Cardinality::Many => "many",
    };

    let unique = match spec.unique {
        UniqueMode::None => "none",
        UniqueMode::Value => "value",
        UniqueMode::Identity => "identity",
    };

    json!({
        "ident": spec.ident,
        "value_type": value_type,
        "cardinality": cardinality,
        "unique": unique,
        "is_component": spec.is_component,
        "no_history": spec.no_history,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesodb_core::wire::parse_wire_batch;

    #[test]
    fn test_encode_json_value_wraps_refs_and_tagged_types() {
        assert_eq!(
            encode_json_value(&Value::Ref(42)).unwrap(),
            json!({ "$ref": 42 })
        );
        assert_eq!(
            encode_json_value(&Value::Keyword(":type/function".into())).unwrap(),
            json!({ "$keyword": ":type/function" })
        );
        assert_eq!(
            encode_json_value(&Value::Timestamp(1_700_000_000)).unwrap(),
            json!({ "$timestamp": 1_700_000_000 })
        );
        assert_eq!(
            encode_json_value(&Value::decimal(12345, 2)).unwrap(),
            json!({ "$decimal": "123.45" })
        );
        assert_eq!(
            encode_json_value(&Value::Bytes(vec![0xde, 0xad])).unwrap(),
            json!({ "$bytes": "dead" })
        );
    }

    #[test]
    fn test_encode_collection_preserves_homogeneous_refs() {
        let input = QueryInput::Collection(vec![Value::Ref(1), Value::Ref(u64::MAX - 1)]);
        let encoded = encode_query_input(&input).unwrap();
        assert_eq!(
            encoded,
            json!({
                "$collection": [
                    { "$ref": 1 },
                    { "$ref": u64::MAX - 1 }
                ]
            })
        );
    }

    #[test]
    fn test_build_flight_ticket_with_inputs() {
        let opts = QueryOptions {
            inputs: vec![QueryInput::Collection(vec![
                Value::String("rust:a::f1".into()),
                Value::String("rust:a::f2".into()),
            ])],
            ..Default::default()
        };
        let bytes = build_flight_ticket_bytes(
            "[:find ?fqsn :in $ [?fqsn ...] :where [?e :symbol/fqsn ?fqsn]]",
            &opts,
            Some(5000),
        )
        .unwrap();
        let parsed: JsonValue = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["timeout_ms"], json!(5000));
        assert_eq!(
            parsed["inputs"],
            json!([{ "$collection": ["rust:a::f1", "rust:a::f2"] }])
        );
    }

    #[test]
    fn test_encode_json_value_remaining_types_and_non_finite_error() {
        assert_eq!(
            encode_json_value(&Value::Boolean(true)).unwrap(),
            json!(true)
        );
        assert_eq!(encode_json_value(&Value::Int64(-42)).unwrap(), json!(-42));
        assert_eq!(encode_json_value(&Value::Float64(3.5)).unwrap(), json!(3.5));
        assert_eq!(
            encode_json_value(&Value::String("hello".into())).unwrap(),
            json!("hello")
        );
        let uuid = [
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
            0x0f, 0x10,
        ];
        assert_eq!(
            encode_json_value(&Value::Uuid(uuid)).unwrap(),
            json!({ "$uuid": "01020304-0506-0708-090a-0b0c0d0e0f10" })
        );
        assert_eq!(
            encode_json_value(&Value::List(vec![Value::Int64(1), Value::Ref(2)])).unwrap(),
            json!([1, { "$ref": 2 }])
        );
        assert!(encode_json_value(&Value::Float64(f64::NAN)).is_err());
        assert!(encode_json_value(&Value::Float64(f64::INFINITY)).is_err());
    }

    #[test]
    fn test_wire_batch_builder_roundtrips_all_10_value_types() {
        let uuid = [
            0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80, 0x90, 0xa0, 0xb0, 0xc0, 0xd0, 0xe0,
            0xf0, 0x01,
        ];
        let f = |e, ident: &str, v, op, cas_old_v, valid_time| Fact {
            e,
            ident: ident.into(),
            v,
            op,
            cas_old_v,
            valid_time,
        };
        let facts = vec![
            f(
                1,
                ":t/bool",
                Value::Boolean(true),
                true,
                Some(Value::Boolean(false)),
                Some(1_700_000_000),
            ),
            f(2, ":t/int", Value::Int64(-99), true, None, None),
            f(3, ":t/float", Value::Float64(2.25), true, None, None),
            f(4, ":t/str", Value::String("lena".into()), true, None, None),
            f(5, ":t/ref", Value::Ref(42), true, None, None),
            f(
                6,
                ":t/ts",
                Value::Timestamp(1_700_000_123),
                true,
                None,
                None,
            ),
            f(7, ":t/uuid", Value::Uuid(uuid), true, None, None),
            f(
                8,
                ":t/kw",
                Value::Keyword(":lang/rust".into()),
                true,
                None,
                None,
            ),
            f(9, ":t/dec", Value::decimal(123456, 3), true, None, None),
            f(
                10,
                ":t/bytes",
                Value::Bytes(vec![0xca, 0xfe, 0xba, 0xbe]),
                false,
                None,
                None,
            ),
        ];

        let mut builder = WireBatchBuilder::new(facts.len());
        for fact in &facts {
            builder.append(fact).unwrap();
        }
        let batch = builder.finish().unwrap();
        let decoded = parse_wire_batch(&batch).unwrap();
        assert_eq!(decoded, facts);

        let mut list_builder = WireBatchBuilder::new(1);
        let list_fact = f(
            11,
            ":t/list",
            Value::List(vec![Value::Int64(1)]),
            true,
            None,
            None,
        );
        assert!(list_builder.append(&list_fact).is_err());
    }

    #[test]
    fn test_encode_query_input_all_variants_and_full_flight_ticket() {
        let rel = QueryInput::Relation(vec![
            vec![Value::Ref(10), Value::String("a".into())],
            vec![Value::Ref(20), Value::Keyword(":kind/fn".into())],
        ]);
        assert_eq!(
            encode_query_input(&rel).unwrap(),
            json!({
                "$relation": [
                    [{ "$ref": 10 }, "a"],
                    [{ "$ref": 20 }, { "$keyword": ":kind/fn" }]
                ]
            })
        );
        assert_eq!(
            encode_query_input(&QueryInput::Scalar(Value::Ref(7))).unwrap(),
            json!({ "$scalar": { "$ref": 7 } })
        );
        assert_eq!(
            encode_query_input(&QueryInput::Tuple(vec![
                Value::Int64(1),
                Value::Boolean(false)
            ]))
            .unwrap(),
            json!({ "$tuple": [1, false] })
        );
        assert_eq!(
            encode_query_input(&QueryInput::Rules("[[(r ?x) [?x :a 1]]]".into())).unwrap(),
            json!({ "$rules": "[[(r ?x) [?x :a 1]]]" })
        );

        let opts = QueryOptions {
            as_of: Some(1_000),
            as_of_tx: Some(5),
            as_of_tx_time: Some(2_000),
            history: true,
            rules: Some("[[(r ?x) [?x :a 1]]]".into()),
            inputs: vec![QueryInput::Scalar(Value::Ref(9))],
            ..Default::default()
        };
        let bytes =
            build_flight_ticket_bytes("[:find ?e :where [?e :a 1]]", &opts, Some(2500)).unwrap();
        let parsed: JsonValue = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["as_of"], json!(1_000));
        assert_eq!(parsed["as_of_tx"], json!(5));
        assert_eq!(parsed["as_of_tx_time"], json!(2_000));
        assert_eq!(parsed["history"], json!(true));
        assert_eq!(parsed["rules"], json!("[[(r ?x) [?x :a 1]]]"));
        assert_eq!(parsed["timeout_ms"], json!(2500));
        assert_eq!(parsed["inputs"], json!([{ "$scalar": { "$ref": 9 } }]));
    }

    #[test]
    fn test_encode_tx_ops_and_attribute_spec() {
        let add = TxOp::Add {
            e: EntityRef::Id(1),
            ident: ":symbol/name".into(),
            v: TxValue::Literal(Value::String("main".into())),
            valid_time: Some(100),
        };
        assert_eq!(
            encode_tx_op(&add).unwrap(),
            json!({
                "op": "add",
                "e": 1,
                "ident": ":symbol/name",
                "v": "main",
                "valid_time": 100
            })
        );

        let retract = TxOp::Retract {
            e: EntityRef::TempId("tmp-1".into()),
            ident: ":call/callee".into(),
            v: TxValue::Ref(EntityRef::LookupRef(
                ":symbol/fqsn".into(),
                Box::new(Value::String("rust:a::b".into())),
            )),
            valid_time: None,
        };
        assert_eq!(
            encode_tx_op(&retract).unwrap(),
            json!({
                "op": "retract",
                "e": "tmp-1",
                "ident": ":call/callee",
                "v": { "$ref": [":symbol/fqsn", "rust:a::b"] }
            })
        );

        let cas = TxOp::Cas {
            e: EntityRef::Id(2),
            ident: ":symbol/kind".into(),
            old_v: None,
            new_v: Value::Keyword(":kind/function".into()),
            valid_time: Some(200),
        };
        assert_eq!(
            encode_tx_op(&cas).unwrap(),
            json!({
                "op": "cas",
                "e": 2,
                "ident": ":symbol/kind",
                "old_v": null,
                "new_v": { "$keyword": ":kind/function" },
                "valid_time": 200
            })
        );

        let retract_entity = TxOp::RetractEntity {
            e: EntityRef::LookupRef(
                ":symbol/fqsn".into(),
                Box::new(Value::String("rust:a::b".into())),
            ),
            valid_time: Some(300),
        };
        assert_eq!(
            encode_tx_op(&retract_entity).unwrap(),
            json!({
                "op": "retract_entity",
                "e": [":symbol/fqsn", "rust:a::b"],
                "valid_time": 300
            })
        );

        let retract_range = TxOp::RetractRange {
            e: EntityRef::Id(3),
            ident: ":doc/text".into(),
            valid_from: 10,
            valid_to: 20,
        };
        assert_eq!(
            encode_tx_op(&retract_range).unwrap(),
            json!({
                "op": "retract_range",
                "e": 3,
                "ident": ":doc/text",
                "valid_from": 10,
                "valid_to": 20
            })
        );

        let spec = AttributeSpec::new(":symbol/fqsn", ValueType::String)
            .cardinality(Cardinality::One)
            .unique(UniqueMode::Identity)
            .is_component(false)
            .no_history(true);
        assert_eq!(
            encode_attribute_spec(&spec),
            json!({
                "ident": ":symbol/fqsn",
                "value_type": "string",
                "cardinality": "one",
                "unique": "identity",
                "is_component": false,
                "no_history": true
            })
        );
    }
}
