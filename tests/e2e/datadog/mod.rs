pub mod logs;
pub mod metrics;
#[cfg(feature = "e2e-tests-opentelemetry")]
pub mod otlp_traces;
pub mod traces;

use base64::{Engine, prelude::BASE64_STANDARD};
use datadog_proto::trace::AgentPayload;
use prost::Message;
use reqwest::{Client, Method};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use tracing::trace;
use vector_common::decompression::CappedDecoder;

fn fake_intake_vector_address() -> String {
    std::env::var("FAKE_INTAKE_VECTOR_ENDPOINT")
        .unwrap_or_else(|_| "http://127.0.0.1:8082".to_string())
}

fn fake_intake_agent_address() -> String {
    std::env::var("FAKE_INTAKE_AGENT_ENDPOINT")
        .unwrap_or_else(|_| "http://127.0.0.1:8083".to_string())
}

#[derive(Deserialize, Debug)]
struct FakeIntakePayload<D> {
    // When string, base64 encoded
    data: D,
    encoding: String,
    #[serde(rename = "timestamp")]
    _timestamp: String,
}

type FakeIntakePayloadJson = FakeIntakePayload<Value>;

type FakeIntakePayloadRaw = FakeIntakePayload<String>;

trait FakeIntakeResponseT {
    fn build_url(base: &str, endpoint: &str) -> String;
}

#[derive(Deserialize, Debug)]
struct FakeIntakeResponse<P> {
    payloads: Vec<P>,
}

type FakeIntakeResponseJson = FakeIntakeResponse<FakeIntakePayloadJson>;

impl FakeIntakeResponseT for FakeIntakeResponseJson {
    fn build_url(base: &str, endpoint: &str) -> String {
        format!("{base}/fakeintake/payloads?endpoint={endpoint}&format=json")
    }
}

type FakeIntakeResponseRaw = FakeIntakeResponse<FakeIntakePayloadRaw>;

impl FakeIntakeResponseT for FakeIntakeResponseRaw {
    fn build_url(base: &str, endpoint: &str) -> String {
        format!("{base}/fakeintake/payloads?endpoint={endpoint}")
    }
}

async fn get_fakeintake_payloads<R>(base: &str, endpoint: &str) -> R
where
    R: FakeIntakeResponseT + DeserializeOwned,
{
    let url = &R::build_url(base, endpoint);
    let response = Client::new()
        .request(Method::GET, url)
        .send()
        .await
        .unwrap_or_else(|_| panic!("Sending GET request to {url} failed"));

    trace!(
        "Fakeintake response headers for {endpoint}: {:?}",
        response.headers()
    );

    response
        .json::<R>()
        .await
        .expect("Parsing fakeintake payloads failed")
}

fn decode_agent_payloads(response: &FakeIntakeResponseRaw) -> Result<Vec<AgentPayload>, String> {
    response
        .payloads
        .iter()
        .map(|payload| {
            let body = BASE64_STANDARD
                .decode(&payload.data)
                .map_err(|error| format!("invalid base64 payload: {error}"))?;
            let body = match payload.encoding.as_str() {
                "" | "identity" => body,
                "gzip" => CappedDecoder::gzip(body.as_slice())
                    .decompress()
                    .map_err(|error| format!("invalid gzip payload: {error}"))?,
                "zstd" => CappedDecoder::zstd(body.as_slice())
                    .and_then(CappedDecoder::decompress)
                    .map_err(|error| format!("invalid zstd payload: {error}"))?,
                encoding => return Err(format!("unsupported payload encoding: {encoding}")),
            };
            AgentPayload::decode(body.as_slice())
                .map_err(|error| format!("invalid AgentPayload: {error}"))
        })
        .collect()
}
