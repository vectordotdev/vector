//! The `gcp_secops_logs` healthcheck reads the configured instance.

use std::time::Duration;

use http::{StatusCode, Uri};
use snafu::Snafu;
use tokio::time::Instant;
use vector_http::empty_body;

use super::service::{diagnostic_read_budget, format_message, read_error_message};
use crate::{gcp::GcpAuthenticator, http::HttpClient, sinks::Healthcheck};

#[derive(Debug, Snafu)]
pub(super) enum SecOpsLogsHealthcheckError {
    #[snafu(display(
        "Invalid request (400){}; check project_id, location and customer_id",
        format_message(message.as_deref())
    ))]
    InvalidRequest { message: Option<String> },
    #[snafu(display(
        "Credentials rejected (401){}; check the key and that it is not a legacy Ingestion API account",
        format_message(message.as_deref())
    ))]
    CredentialsRejected { message: Option<String> },
    #[snafu(display(
        "Permission denied (403){}; check project_id, and that the principal has `chronicle.instances.get` for this healthcheck and `chronicle.logs.import` to send (the Chronicle API Editor role has both). For a custom role without `chronicle.instances.get`, set `healthcheck.enabled = false` on the sink",
        format_message(message.as_deref())
    ))]
    PermissionDenied { message: Option<String> },
    #[snafu(display(
        "Instance not found (404){}; check project_id, location, customer_id and endpoint",
        format_message(message.as_deref())
    ))]
    InstanceNotFound { message: Option<String> },
    #[snafu(display("Unexpected status: {}{}", status, format_message(message.as_deref())))]
    UnexpectedStatus {
        status: StatusCode,
        message: Option<String>,
    },
}

/// `timeout` is the sink's `healthcheck.timeout`, which Vector applies around the whole check.
pub(super) fn build_healthcheck(
    client: HttpClient,
    uri: Uri,
    creds: GcpAuthenticator,
    timeout: Duration,
) -> Healthcheck {
    Box::pin(async move {
        let started = Instant::now();
        let mut request = http::Request::get(uri).body(empty_body())?;
        creds.apply(&mut request);
        let response = client.send(request).await?;
        let status = response.status();
        if status == StatusCode::OK {
            return Ok(());
        }
        let budget = diagnostic_read_budget(timeout, started.elapsed());
        let message = read_error_message(response.into_body(), budget).await;
        Err(healthcheck_error(status, message))
    })
}

pub(super) fn healthcheck_error(status: StatusCode, message: Option<String>) -> crate::Error {
    match status {
        StatusCode::BAD_REQUEST => SecOpsLogsHealthcheckError::InvalidRequest { message }.into(),
        StatusCode::UNAUTHORIZED => {
            SecOpsLogsHealthcheckError::CredentialsRejected { message }.into()
        }
        StatusCode::FORBIDDEN => SecOpsLogsHealthcheckError::PermissionDenied { message }.into(),
        StatusCode::NOT_FOUND => SecOpsLogsHealthcheckError::InstanceNotFound { message }.into(),
        status => SecOpsLogsHealthcheckError::UnexpectedStatus { status, message }.into(),
    }
}
