use super::types::*;
use crate::{
    config::{parse_api_url, ApiToken, Config},
    dns::{record_key, valid_hostname, RecordKey},
    error::{Error, Result},
};
use reqwest::{header, Client as HttpClient, StatusCode, Url};
use serde::Deserialize;
use serde_json::json;
use std::{collections::HashSet, time::Duration};

pub(crate) const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_BACKOFF: Duration = Duration::from_secs(10);

struct AttemptError {
    error: Error,
    retryable: bool,
}

impl AttemptError {
    fn transport() -> Self {
        Self {
            error: Error::Transport,
            retryable: true,
        }
    }

    fn invalid_response() -> Self {
        Self {
            error: Error::UpstreamResponse,
            retryable: true,
        }
    }
}

fn backoff_delay(base: Duration, retry: u32) -> Duration {
    base.saturating_mul(2u32.saturating_pow(retry))
        .min(MAX_BACKOFF)
}

#[derive(Clone)]
pub struct Client {
    http_client: HttpClient,
    api_url: Url,
    max_retries: u32,
    retry_base: Duration,
}

impl Client {
    pub fn new(api_token: &str, max_retries: u32, retry_base: Duration) -> Result<Self> {
        Self::build(
            &ApiToken::new(api_token)?,
            parse_api_url("https://njal.la/api/1/")?,
            Duration::from_secs(3),
            Duration::from_secs(10),
            max_retries,
            retry_base,
        )
    }

    pub fn from_config(config: &Config) -> Result<Self> {
        Self::build(
            &config.njalla_api_token,
            parse_api_url(config.njalla_api_url.as_str())?,
            config.njalla_connect_timeout,
            config.njalla_request_timeout,
            config.njalla_max_retries,
            config.njalla_retry_base,
        )
    }

    fn build(
        token: &ApiToken,
        api_url: Url,
        connect: Duration,
        timeout: Duration,
        max_retries: u32,
        retry_base: Duration,
    ) -> Result<Self> {
        if connect.is_zero() || connect > timeout || timeout > Duration::from_secs(3600) {
            return Err(Error::Configuration("Njalla HTTP timeouts"));
        }
        if max_retries > 10 || retry_base > MAX_BACKOFF {
            return Err(Error::Configuration("Njalla retry settings"));
        }
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, token.header());
        let http_client = HttpClient::builder()
            .default_headers(headers)
            .connect_timeout(connect)
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never());
        #[cfg(test)]
        let http_client = if api_url.scheme() == "http" {
            http_client.no_proxy()
        } else {
            http_client
        };
        let http_client = http_client
            .build()
            .map_err(|_| Error::Configuration("Njalla HTTP client"))?;
        Ok(Self {
            http_client,
            api_url,
            max_retries,
            retry_base,
        })
    }

    async fn pause(&self, method: &str, retry: u32, failure: &AttemptError) {
        tracing::warn!(method, error = %failure.error, "Retrying Njalla request");
        tokio::time::sleep(backoff_delay(self.retry_base, retry)).await;
    }

    async fn call_api<T: for<'de> Deserialize<'de>>(&self, request: JsonRpcRequest) -> Result<T> {
        let mut retry = 0;
        loop {
            match self.attempt_call_api(&request).await {
                Ok(value) => return Ok(value),
                Err(failure) if failure.retryable && retry < self.max_retries => {
                    self.pause(&request.method, retry, &failure).await;
                    retry += 1;
                }
                Err(failure) => return Err(failure.error),
            }
        }
    }

    async fn attempt_call_api<T: for<'de> Deserialize<'de>>(
        &self,
        request: &JsonRpcRequest,
    ) -> std::result::Result<T, AttemptError> {
        let mut response = self
            .http_client
            .post(self.api_url.clone())
            .json(request)
            .send()
            .await
            .map_err(|_| AttemptError::transport())?;
        let status = response.status();
        if status != StatusCode::OK {
            return Err(AttemptError {
                retryable: status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error(),
                error: Error::UpstreamStatus(status),
            });
        }
        let too_large = || AttemptError {
            error: Error::UpstreamTooLarge,
            retryable: false,
        };
        if response
            .content_length()
            .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
        {
            return Err(too_large());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| AttemptError::transport())?
        {
            if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
        }

        let envelope: JsonRpcResponse =
            serde_json::from_slice(&body).map_err(|_| AttemptError::invalid_response())?;
        if envelope.jsonrpc != "2.0" || envelope.id != request.id {
            return Err(AttemptError::invalid_response());
        }
        match (envelope.result, envelope.error) {
            (Some(result), None) if result.is_object() => {
                serde_json::from_value(result).map_err(|_| AttemptError::invalid_response())
            }
            (None, Some(error)) => Err(AttemptError {
                error: Error::UpstreamRpc(error.code),
                retryable: false,
            }),
            _ => Err(AttemptError::invalid_response()),
        }
    }

    pub async fn list_domains(&self) -> Result<Vec<Domain>> {
        #[derive(Deserialize)]
        struct Domains {
            domains: Vec<Domain>,
        }

        let mut result: Domains = self
            .call_api(JsonRpcRequest::new("list-domains", json!({})))
            .await?;
        for domain in &mut result.domains {
            domain.name = Config::normalize_domain(&domain.name);
            if !valid_hostname(&domain.name) {
                return Err(Error::UpstreamResponse);
            }
        }
        Ok(result.domains)
    }

    pub async fn list_records(&self, domain: &str) -> Result<Vec<DnsRecord>> {
        #[derive(Deserialize)]
        struct Records {
            records: Vec<DnsRecord>,
        }

        let result: Records = self
            .call_api(JsonRpcRequest::new(
                "list-records",
                json!({"domain": domain}),
            ))
            .await?;
        let mut ids = HashSet::new();
        for record in &result.records {
            if !valid_id(&record.id) || !ids.insert(&record.id) {
                return Err(Error::UpstreamResponse);
            }
        }
        Ok(result.records)
    }

    pub async fn add_record(&self, request: AddRecordRequest) -> Result<DnsRecord> {
        let ttl = Some(request.ttl);
        self.add_record_with_ttl(request, ttl).await
    }

    pub(crate) async fn add_record_with_ttl(
        &self,
        mut request: AddRecordRequest,
        expected_ttl: Option<u32>,
    ) -> Result<DnsRecord> {
        if request.name.is_empty() {
            request.name = "@".to_owned();
        }
        let expected = RecordKey::from(&request);
        let params = serde_json::to_value(&request).map_err(|_| Error::InvalidRequest)?;
        let rpc = JsonRpcRequest::new("add-record", params);
        let mut retry = 0;
        loop {
            match self.attempt_call_api::<DnsRecord>(&rpc).await {
                Ok(record) => {
                    return verify_write(record, &request.domain, &expected, None, expected_ttl)
                }
                Err(failure) if failure.retryable && retry < self.max_retries => {
                    self.pause(&rpc.method, retry, &failure).await;
                    let records = self.list_records(&request.domain).await?;
                    if let Some(record) = records.into_iter().find(|record| {
                        record_key(record, &request.domain).as_ref() == Some(&expected)
                    }) {
                        return verify_write(
                            record,
                            &request.domain,
                            &expected,
                            None,
                            expected_ttl,
                        );
                    }
                    retry += 1;
                }
                Err(failure) => return Err(failure.error),
            }
        }
    }

    pub(crate) async fn edit_record(
        &self,
        request: AddRecordRequest,
        id: &str,
        expected_ttl: Option<u32>,
    ) -> Result<()> {
        let expected = RecordKey::from(&request);
        let mut params = serde_json::to_value(&request).map_err(|_| Error::InvalidRequest)?;
        if let Some(fields) = params.as_object_mut() {
            fields.insert("id".into(), json!(id));
        }
        // A repeated edit sets the same fields on the same record.
        let record = self
            .call_api(JsonRpcRequest::new("edit-record", params))
            .await?;
        verify_write(record, &request.domain, &expected, Some(id), expected_ttl)?;
        Ok(())
    }

    pub async fn remove_record(&self, request: RemoveRecordRequest) -> Result<()> {
        if !valid_id(&request.id) {
            return Err(Error::InvalidRequest);
        }
        let params = serde_json::to_value(&request).map_err(|_| Error::InvalidRequest)?;
        #[derive(Deserialize)]
        struct Removal {
            status: String,
        }

        match self
            .call_api::<Removal>(JsonRpcRequest::new("remove-record", params))
            .await
        {
            Ok(result) if result.status == "removed" => Ok(()),
            Ok(_) => Err(Error::UpstreamResponse),
            Err(Error::UpstreamRpc(404)) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|byte| byte.is_ascii_graphic())
}

fn verify_write(
    record: DnsRecord,
    zone: &str,
    expected: &RecordKey,
    id: Option<&str>,
    expected_ttl: Option<u32>,
) -> Result<DnsRecord> {
    if valid_id(&record.id)
        && id.is_none_or(|id| id == record.id)
        && expected_ttl.is_none_or(|ttl| record.ttl == Some(ttl))
        && record_key(&record, zone).as_ref() == Some(expected)
    {
        Ok(record)
    } else {
        Err(Error::UpstreamResponse)
    }
}
