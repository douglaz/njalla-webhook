use crate::{
    config::Config,
    njalla::{AddRecordRequest, DnsRecord},
};
use std::net::{Ipv4Addr, Ipv6Addr};

pub(crate) fn valid_hostname(name: &str) -> bool {
    valid_name(name, false)
}

pub(crate) fn valid_owner(name: &str) -> bool {
    name == "*" || name.len() <= 253 && valid_name(name.strip_prefix("*.").unwrap_or(name), true)
}

fn valid_name(name: &str, allow_underscore: bool) -> bool {
    name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || byte == b'-' || allow_underscore && byte == b'_'
                })
        })
}

pub(crate) fn relative_name<'a>(name: &'a str, zone: &str) -> Option<&'a str> {
    if name == zone {
        Some("")
    } else {
        name.strip_suffix(zone)?.strip_suffix('.')
    }
}

pub(crate) fn affixed_apex(name: &str, zone: &str) -> bool {
    name.strip_suffix(zone)
        .and_then(|prefix| prefix.strip_suffix('-'))
        .and_then(|prefix| prefix.rsplit_once('.'))
        .is_some_and(|(prefix, kind)| {
            !prefix.is_empty()
                && matches!(
                    kind,
                    "a" | "aaaa"
                        | "cname"
                        | "txt"
                        | "ns"
                        | "ptr"
                        | "srv"
                        | "mx"
                        | "naptr"
                        | "soa"
                        | "caa"
                )
        })
}

pub(crate) fn stored_name(name: &str, zone: &str, kind: &str) -> Option<String> {
    let rooted = name.ends_with('.');
    let name = Config::normalize_domain(name);
    if !rooted && matches!(name.as_str(), "" | "@") {
        return Some(String::new());
    }
    if !valid_owner(&name) {
        return None;
    }
    if kind == "TXT" && affixed_apex(&name, zone) {
        Some(name)
    } else if rooted {
        relative_name(&name, zone).map(str::to_owned)
    } else {
        Some(name)
    }
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct RecordKey {
    pub name: String,
    pub kind: String,
    pub content: String,
    pub priority: Option<u16>,
    pub weight: Option<u16>,
    pub port: Option<u16>,
}

impl From<&AddRecordRequest> for RecordKey {
    fn from(value: &AddRecordRequest) -> Self {
        Self {
            name: if value.name == "@" {
                String::new()
            } else {
                value.name.clone()
            },
            kind: value.record_type.clone(),
            content: value.content.clone(),
            priority: value.priority,
            weight: value.weight,
            port: value.port,
        }
    }
}

pub(crate) fn record_key(record: &DnsRecord, zone: &str) -> Option<RecordKey> {
    let kind = record.record_type.to_ascii_uppercase();
    let name = stored_name(&record.name, zone, &kind)?;
    let priority = match kind.as_str() {
        "MX" | "SRV" => Some(record.priority?),
        _ => None,
    };
    let srv = if kind == "SRV" {
        (Some(record.weight?), Some(record.port?))
    } else {
        (None, None)
    };
    Some(RecordKey {
        name,
        content: if kind == "TXT" {
            // Njalla returns literal TXT data.
            record.content.clone()
        } else {
            canonical_target(&kind, &record.content)?
        },
        kind,
        priority,
        weight: srv.0,
        port: srv.1,
    })
}

pub(crate) fn managed(kind: &str) -> bool {
    matches!(kind, "A" | "AAAA" | "CNAME" | "TXT" | "MX" | "SRV")
}

pub(crate) fn canonical_target(kind: &str, value: &str) -> Option<String> {
    match kind {
        "A" => value
            .parse::<Ipv4Addr>()
            .ok()
            .map(|value| value.to_string()),
        "AAAA" => value
            .parse::<Ipv6Addr>()
            .ok()
            .map(|value| value.to_string()),
        "CNAME" | "MX" | "SRV" => {
            let name = Config::normalize_domain(value);
            if matches!(kind, "MX" | "SRV") && value == "." {
                Some(value.to_owned())
            } else {
                valid_name(&name, kind == "CNAME").then_some(name)
            }
        }
        "TXT" if value.starts_with('"') => unquote_txt(value),
        "TXT" => Some(value.to_owned()),
        _ => None,
    }
}

fn unquote_txt(value: &str) -> Option<String> {
    let mut bytes = value.bytes().peekable();
    let mut decoded = Vec::new();
    while bytes.next()? == b'"' {
        loop {
            match bytes.next()? {
                b'"' => break,
                b'\\' => {
                    let next = bytes.next()?;
                    if next.is_ascii_digit() {
                        let second = bytes.next()?;
                        let third = bytes.next()?;
                        if !second.is_ascii_digit() || !third.is_ascii_digit() {
                            return None;
                        }
                        let number = u16::from(next - b'0') * 100
                            + u16::from(second - b'0') * 10
                            + u16::from(third - b'0');
                        decoded.push(u8::try_from(number).ok()?);
                    } else {
                        decoded.push(next);
                    }
                }
                byte => decoded.push(byte),
            }
        }
        if bytes.peek().is_none() {
            return String::from_utf8(decoded).ok();
        }
        while bytes.peek().is_some_and(u8::is_ascii_whitespace) {
            bytes.next();
        }
        if bytes.peek().is_none() {
            return String::from_utf8(decoded).ok();
        }
    }
    None
}

pub(crate) fn quote_txt(value: &str) -> String {
    use std::fmt::Write;
    let mut quoted = String::from("\"");
    for byte in value.bytes() {
        match byte {
            b'"' | b'\\' => {
                quoted.push('\\');
                quoted.push(char::from(byte));
            }
            b' '..=b'~' => quoted.push(char::from(byte)),
            _ => {
                let _ = write!(quoted, "\\{byte:03}");
            }
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn txt_presentation_round_trips_literal_data() {
        for text in [
            "plain",
            "",
            "quotation \" and slash \\",
            "café",
            "a\nb",
            " leading and trailing ",
        ] {
            assert_eq!(unquote_txt(&quote_txt(text)).as_deref(), Some(text));
        }
        assert_eq!(
            unquote_txt(r#""hello" " world\033""#).as_deref(),
            Some("hello world!")
        );
        for invalid in [
            r#""unclosed"#,
            r#""\999""#,
            r#""\1a0""#,
            r#""closed" trailing"#,
        ] {
            assert!(unquote_txt(invalid).is_none());
        }
    }

    #[test]
    fn name_conversion_has_label_boundaries() {
        assert_eq!(stored_name("@", "example.test", "A").as_deref(), Some(""));
        assert_eq!(
            stored_name("WWW.Example.Test.", "example.test", "A").as_deref(),
            Some("www")
        );
        assert_eq!(
            stored_name("example.test", "example.test", "A").as_deref(),
            Some("example.test")
        );
        assert_eq!(stored_name("badexample.test.", "example.test", "A"), None);
        assert_eq!(
            stored_name("_registry.a-example.test", "example.test", "TXT").as_deref(),
            Some("_registry.a-example.test")
        );
    }
}
