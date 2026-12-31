#[cfg(any(feature = "sources-aws_sqs", feature = "sources-aws_s3"))]
use serde::{Deserialize, Deserializer, de};

use crate::aws::ClientBuilder;

#[cfg(any(feature = "sources-aws_sqs", feature = "sources-aws_s3"))]
const MAX_POLL_SECS: u32 = 20;

#[cfg(any(feature = "sources-aws_sqs", feature = "sources-aws_s3"))]
pub(crate) fn deserialize_poll_secs<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let poll_secs = u32::deserialize(deserializer)?;
    if poll_secs > MAX_POLL_SECS {
        return Err(de::Error::invalid_value(
            de::Unexpected::Unsigned(poll_secs.into()),
            &format!("an integer between 0 and {MAX_POLL_SECS}").as_str(),
        ));
    }
    Ok(poll_secs)
}

pub(crate) struct SqsClientBuilder;

impl ClientBuilder for SqsClientBuilder {
    type Client = aws_sdk_sqs::client::Client;

    fn build(&self, config: &aws_types::SdkConfig) -> Self::Client {
        aws_sdk_sqs::client::Client::new(config)
    }
}
