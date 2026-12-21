use crate::{
    dns::valid_hostname,
    error::{Error, Result},
};
use reqwest::{header::HeaderValue, Url};
use std::{
    env,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

#[derive(Clone)]
pub struct ApiToken(HeaderValue);

impl std::fmt::Debug for ApiToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

impl ApiToken {
    pub fn new(value: &str) -> Result<Self> {
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(Error::Configuration("NJALLA_API_TOKEN"));
        }
        let mut header = HeaderValue::from_str(&format!("Njalla {value}"))
            .map_err(|_| Error::Configuration("NJALLA_API_TOKEN"))?;
        header.set_sensitive(true);
        Ok(Self(header))
    }

    pub(crate) fn header(&self) -> HeaderValue {
        self.0.clone()
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub njalla_api_token: ApiToken,
    pub njalla_api_url: Url,
    pub njalla_connect_timeout: Duration,
    pub njalla_request_timeout: Duration,
    pub webhook_addr: SocketAddr,
    pub health_addr: Option<SocketAddr>,
    pub domain_filter: Option<Vec<String>>,
    pub dry_run: bool,
    pub get_records_timeout: Option<Duration>,
    pub request_timeout: Duration,
    pub njalla_max_retries: u32,
    pub njalla_retry_base: Duration,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        dotenvy::dotenv().ok();
        Self::parse(|key| match env::var(key) {
            Ok(value) => Ok(Some(value)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(env::VarError::NotUnicode(_)) => Err(Error::Configuration(key)),
        })
    }

    fn parse(read: impl Fn(&'static str) -> Result<Option<String>>) -> Result<Self> {
        let value =
            |key, default: &str| Ok::<_, Error>(read(key)?.unwrap_or_else(|| default.to_owned()));
        let number = |key, default, min, max| {
            value(key, default)?
                .parse::<u64>()
                .ok()
                .filter(|n| (min..=max).contains(n))
                .ok_or(Error::Configuration(key))
        };
        let seconds = |key, default, min| {
            Ok::<_, Error>(Duration::from_secs(number(key, default, min, 3600)?))
        };
        let njalla_api_token = ApiToken::new(&value("NJALLA_API_TOKEN", "")?)?;
        let njalla_api_url = parse_api_url(&value("NJALLA_API_URL", "https://njal.la/api/1/")?)?;
        let njalla_connect_timeout = seconds("NJALLA_CONNECT_TIMEOUT_SECS", "3", 1)?;
        let njalla_request_timeout = seconds("NJALLA_REQUEST_TIMEOUT_SECS", "10", 1)?;
        if njalla_connect_timeout > njalla_request_timeout {
            return Err(Error::Configuration("NJALLA_CONNECT_TIMEOUT_SECS"));
        }

        let webhook_host = bind_address(&value("WEBHOOK_HOST", "loopback")?, "WEBHOOK_HOST")?;
        let webhook_port = number("WEBHOOK_PORT", "8888", 1, u16::MAX.into())? as u16;
        let health_addr = read("WEBHOOK_HEALTH_PORT")?
            .map(|port| {
                let port = port
                    .parse::<u16>()
                    .ok()
                    .filter(|port| *port != 0 && *port != webhook_port)
                    .ok_or(Error::Configuration("WEBHOOK_HEALTH_PORT"))?;
                let host = read("WEBHOOK_HEALTH_HOST")?.map_or(Ok(webhook_host), |host| {
                    bind_address(&host, "WEBHOOK_HEALTH_HOST")
                })?;
                Ok(SocketAddr::new(host, port))
            })
            .transpose()?;
        if health_addr.is_none() && read("WEBHOOK_HEALTH_HOST")?.is_some() {
            return Err(Error::Configuration("WEBHOOK_HEALTH_PORT"));
        }

        let domain_filter = read("DOMAIN_FILTER")?
            .map(|value| {
                let mut domains = Vec::new();
                for domain in value
                    .split(',')
                    .map(str::trim)
                    .filter(|domain| !domain.is_empty())
                    .map(Self::normalize_domain)
                {
                    if !valid_hostname(&domain) {
                        return Err(Error::Configuration("DOMAIN_FILTER"));
                    }
                    if !domains.contains(&domain) {
                        domains.push(domain);
                    }
                }
                Ok(domains)
            })
            .transpose()?
            .filter(|domains| !domains.is_empty());

        let records_timeout = seconds("GET_RECORDS_TIMEOUT_SECS", "0", 0)?;
        let request_timeout = seconds("WEBHOOK_REQUEST_TIMEOUT_SECS", "60", 1)?;
        let njalla_max_retries = number("NJALLA_MAX_RETRIES", "3", 0, 10)? as u32;
        Ok(Self {
            njalla_api_token,
            njalla_api_url,
            njalla_connect_timeout,
            njalla_request_timeout,
            webhook_addr: SocketAddr::new(webhook_host, webhook_port),
            health_addr,
            domain_filter,
            dry_run: value("DRY_RUN", "false")?
                .parse()
                .map_err(|_| Error::Configuration("DRY_RUN"))?,
            get_records_timeout: (!records_timeout.is_zero()).then_some(records_timeout),
            request_timeout,
            njalla_max_retries,
            njalla_retry_base: Duration::from_millis(number(
                "NJALLA_RETRY_BASE_MS",
                "500",
                u64::from(njalla_max_retries > 0),
                10_000,
            )?),
        })
    }

    pub(crate) fn normalize_domain(value: &str) -> String {
        value
            .strip_suffix('.')
            .unwrap_or(value)
            .to_ascii_lowercase()
    }
}

fn bind_address(value: &str, key: &'static str) -> Result<IpAddr> {
    match value {
        "loopback" => Ok(Ipv4Addr::LOCALHOST.into()),
        "all" => Ok(Ipv4Addr::UNSPECIFIED.into()),
        _ => value.parse().map_err(|_| Error::Configuration(key)),
    }
}

pub(crate) fn parse_api_url(value: &str) -> Result<Url> {
    let invalid = || Error::Configuration("NJALLA_API_URL");
    let url = Url::parse(value).map_err(|_| invalid())?;
    let loopback = url.host_str().is_some_and(|host| {
        host.trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|addr| addr.is_loopback())
    });
    if url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
        || !(url.scheme() == "https" || url.scheme() == "http" && loopback)
        || value.bytes().any(|byte| byte.is_ascii_whitespace())
        || !value.starts_with(&format!("{}://", url.scheme()))
        || value
            .split('/')
            .nth(2)
            .is_some_and(|authority| authority.is_empty() || authority.contains('@'))
    {
        return Err(invalid());
    }
    Ok(url)
}

#[cfg(test)]
pub(crate) fn test_config(url: &str, filter: Option<Vec<&str>>) -> Config {
    Config::parse(|key| {
        Ok(match key {
            "NJALLA_API_TOKEN" => Some("fixture-secret".into()),
            "NJALLA_API_URL" => Some(url.into()),
            "DOMAIN_FILTER" => filter.as_ref().map(|domains| domains.join(",")),
            "NJALLA_RETRY_BASE_MS" => Some("1".into()),
            _ => None,
        })
    })
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_errors_identify_the_field_without_echoing_the_value() {
        let fixtures = [
            ("NJALLA_API_TOKEN", ""),
            ("NJALLA_API_TOKEN", "fixture secret"),
            ("NJALLA_API_TOKEN", "fixture-secret\r\n"),
            ("NJALLA_API_URL", "https://fixture-secret@example.test/api"),
            (
                "NJALLA_API_URL",
                "https://example.test/api?key=fixture-secret",
            ),
            ("NJALLA_API_URL", "http://example.test/api"),
            ("NJALLA_API_URL", "https://example.test:0/api"),
            ("NJALLA_API_URL", "https://example.test/api#fragment"),
            ("NJALLA_API_URL", "https:///missing-authority"),
            ("NJALLA_API_URL", "file:///invalid"),
            ("WEBHOOK_HOST", "fixture-secret"),
            ("WEBHOOK_PORT", "0"),
            ("WEBHOOK_PORT", "65536"),
            ("WEBHOOK_HEALTH_PORT", "8888"),
            ("WEBHOOK_HEALTH_PORT", "0"),
            ("NJALLA_CONNECT_TIMEOUT_SECS", "11"),
            ("NJALLA_REQUEST_TIMEOUT_SECS", "0"),
            ("WEBHOOK_REQUEST_TIMEOUT_SECS", "99999"),
            ("GET_RECORDS_TIMEOUT_SECS", "fixture-secret"),
            ("NJALLA_MAX_RETRIES", "11"),
            ("NJALLA_RETRY_BASE_MS", "10001"),
            ("NJALLA_RETRY_BASE_MS", "0"),
            ("DRY_RUN", "fixture-secret"),
            ("DOMAIN_FILTER", "example.test,invalid..test"),
        ];
        for (field, value) in fixtures {
            let error = Config::parse(|key| {
                Ok(if key == field {
                    Some(value.into())
                } else if key == "NJALLA_API_TOKEN" {
                    Some("fixture-secret".into())
                } else {
                    None
                })
            })
            .unwrap_err();
            assert!(error.to_string().contains(field));
            assert!(!format!("{error:?} {error}").contains("fixture-secret"));
        }
    }

    #[test]
    fn domain_filter_is_unrestricted_without_nonblank_entries() {
        for (value, expected) in [
            (None, None),
            (Some(""), None),
            (Some(",,,"), None),
            (Some(" , , "), None),
            (Some("  \t"), None),
            (Some("example.test,"), Some(vec!["example.test".to_owned()])),
        ] {
            let config = test_config("https://example.test/api", value.map(|value| vec![value]));
            assert_eq!(config.domain_filter, expected);
        }
    }

    #[test]
    fn zero_retries_allow_zero_delay_and_service_links_do_not_set_probe_ports() {
        let config = Config::parse(|key| {
            Ok(match key {
                "NJALLA_API_TOKEN" => Some("fixture-secret".into()),
                "NJALLA_MAX_RETRIES" | "NJALLA_RETRY_BASE_MS" => Some("0".into()),
                "HEALTH_PORT" => Some("tcp://health:8080".into()),
                _ => None,
            })
        })
        .unwrap();
        assert_eq!(config.njalla_max_retries, 0);
        assert!(config.njalla_retry_base.is_zero());
        assert!(config.health_addr.is_none());
    }

    #[test]
    fn defaults_are_safe_and_tokens_are_redacted() {
        let config = test_config(
            "https://example.test/api",
            Some(vec![" EXAMPLE.TEST.", "example.test"]),
        );
        assert!(config.webhook_addr.ip().is_loopback());
        assert_eq!(config.webhook_addr.port(), 8888);
        assert_eq!(
            config.domain_filter.as_deref(),
            Some(["example.test".into()].as_slice())
        );
        assert!(config.get_records_timeout.is_none());
        assert!(config.njalla_api_token.header().is_sensitive());
        assert!(!format!("{config:?}").contains("fixture-secret"));
    }
}
