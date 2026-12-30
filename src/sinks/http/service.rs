//! Service implementation for the `http` sink.

use std::str::FromStr;

use bytes::Bytes;
use http::{
    HeaderName, HeaderValue, Method, Request,
    header::{CONTENT_ENCODING, CONTENT_TYPE},
};
use snafu::ResultExt;

use super::{config::HttpMethod, sink::PartitionKey};
use crate::{
    http::{Auth, MaybeAuth},
    sinks::{
        HTTPRequestBuilderSnafu,
        util::{
            UriSerde,
            http::{HttpRequest, HttpServiceRequestBuilder},
        },
    },
};

#[derive(Debug, Clone)]
pub(super) struct HttpSinkRequestBuilder {
    method: HttpMethod,
    auth: Option<Auth>,
    static_uri: Option<(http::Uri, Option<Auth>)>,
    static_headers: Vec<(HeaderName, HeaderValue)>,
    template_header_names: Vec<HeaderName>,
    content_type: Option<String>,
    content_encoding: Option<String>,
}

impl HttpSinkRequestBuilder {
    /// Creates a new `HttpSinkRequestBuilder`.
    ///
    /// `static_headers` are inserted in order, so a later entry replaces an earlier one with the
    /// same name. `template_header_names` matches the order of `PartitionKey::headers`.
    pub(super) const fn new(
        method: HttpMethod,
        auth: Option<Auth>,
        static_uri: Option<(http::Uri, Option<Auth>)>,
        static_headers: Vec<(HeaderName, HeaderValue)>,
        template_header_names: Vec<HeaderName>,
        content_type: Option<String>,
        content_encoding: Option<String>,
    ) -> Self {
        Self {
            method,
            auth,
            static_uri,
            static_headers,
            template_header_names,
            content_type,
            content_encoding,
        }
    }
}

impl HttpServiceRequestBuilder<PartitionKey> for HttpSinkRequestBuilder {
    fn build(
        &self,
        mut request: HttpRequest<PartitionKey>,
    ) -> Result<Request<Bytes>, crate::Error> {
        let metadata = request.get_additional_metadata();
        let (uri, auth) = match (&metadata.uri, &self.static_uri) {
            (Some(rendered_uri), _) => {
                let uri_serde = UriSerde::from_str(rendered_uri)?;
                let auth = self.auth.choose_one(&uri_serde.auth)?;
                (uri_serde.uri, auth)
            }
            (None, Some((uri, auth))) => (uri.clone(), auth.clone()),
            (None, None) => {
                return Err("Missing static URI in HttpSinkRequestBuilder".into());
            }
        };

        let method: Method = self.method.into();
        let mut builder = Request::builder().method(method).uri(uri);

        if let Some(content_type) = &self.content_type {
            builder = builder.header(CONTENT_TYPE, content_type);
        }

        if let Some(content_encoding) = &self.content_encoding {
            builder = builder.header(CONTENT_ENCODING, content_encoding);
        }

        let headers = builder
            .headers_mut()
            // The request building should not have errors at this point, and if it did it would fail in the call to `body()` also.
            .expect("Failed to access headers in http::Request builder- builder has errors.");

        // Static headers from config
        for (header_name, header_value) in &self.static_headers {
            headers.insert(header_name.clone(), header_value.clone());
        }

        // Template headers from the partition key
        for (header_name, value) in self.template_header_names.iter().zip(&metadata.headers) {
            let header_value = HeaderValue::from_bytes(value.as_bytes())
                .map_err(|e| format!("Invalid header value '{value}': {e}"))?;
            headers.insert(header_name.clone(), header_value);
        }

        // The request building should not have errors at this point
        let mut request = builder
            .body(request.take_payload())
            .context(HTTPRequestBuilderSnafu)
            .map_err(Into::<crate::Error>::into)?;

        if let Some(auth) = auth {
            auth.apply(&mut request);
        }

        Ok(request)
    }
}
