//! # Purpose
//!
//! The request headers a node is sent (CRD ch.35 R35.1.18, ch.21 R-N9 and its status note of 2026-12-23): the
//! `headers` object of a node entry, and the top-level `MM2.json` key `node_headers`, which gives headers to every
//! `https` node of one host. The EVM and the TRON node lists read both through this module.
//!
//! # Public exports
//!
//! - [`parse_header_object`] — the headers of one `headers` object of a node entry.
//! - [`HeaderObjectError`] — why such an object is refused; it names nothing configured.
//! - [`HostHeaders`] / [`NodeHeadersConfigError`] — the `node_headers` setting and why it is refused.
//! - [`node_request_headers`] — the headers of one node: its own, then those of its host.
//! - [`RequestHeaders`] — the headers of one node as a node list carries them; its debug form is `<set>`/`<none>`.
//! - [`https_host`] — the host of an `https` URL, the only URLs host-matched headers go to.
//! - [`HeaderMap`] — the type parsed headers are held in.
//!
//! # Invariants
//!
//! - Header names and values are credentials (CRD ch.35 R35.1.17): no debug form, error text or log line built here
//!   renders one, nor a host name of `node_headers`.
//! - Every value is marked sensitive when it is parsed.
//! - The names `Host`, `Content-Length`, `Transfer-Encoding` and `Connection` (letter case ignored) describe the request
//!   itself and are refused like an invalid name, in every headers object: a node's own `headers` of either family and
//!   each host's object in `node_headers` (CRD ch.35 R35.1.18 item 1).
//! - A host of `node_headers` matches a node only when the node URL's scheme is `https` and its host equals the host
//!   name exactly, letter case ignored, whatever the port: never a prefix, suffix, subdomain or substring, never the
//!   userinfo of a URL.
//! - A header of the node's own entry wins over the same name (letter case ignored) from `node_headers`.

use crate::node_url::SECRET_SET;
use derive_more::Display;
use http::header::{HeaderName, HeaderValue, CONNECTION, CONTENT_LENGTH, HOST, TRANSFER_ENCODING};
/// The type the parsed headers of a node are held in.
pub use http::HeaderMap;
use serde_json::Value as Json;
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::Arc;

/// The top-level `MM2.json` key of host-matched node headers.
const NODE_HEADERS_KEY: &str = "node_headers";

/// The header names that describe the request itself and are refused like an invalid name (CRD ch.35 R35.1.18 item 1).
/// A parsed [`HeaderName`] is lower case, so comparing with these ignores letter case.
const REQUEST_NAMES: [HeaderName; 4] = [HOST, CONTENT_LENGTH, TRANSFER_ENCODING, CONNECTION];

/// Why a `headers` object of a node entry is refused. No variant carries a configured string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderObjectError {
    /// The value is neither absent, `null` nor an object.
    NotAnObject,
    /// A member name is not a valid HTTP header name, or is one of the names that describe the request itself
    /// (`Host`, `Content-Length`, `Transfer-Encoding`, `Connection`).
    BadName,
    /// A member value is not a string, or not a valid HTTP header value.
    BadValue,
}

/// The headers of a `headers` value of a node entry (CRD ch.35 R35.1.18 item 1, ch.21 R-N9). `null` and an empty object
/// are no headers. A second spelling of the same name (letter case) replaces the first.
///
/// # Errors
///
/// A [`HeaderObjectError`] when the value is not an object, a name is not a valid HTTP header name or is one of `Host`,
/// `Content-Length`, `Transfer-Encoding` and `Connection` (letter case ignored), or a value is not a string that is a
/// valid HTTP header value.
pub fn parse_header_object(value: &Json) -> Result<HeaderMap, HeaderObjectError> {
    match value {
        Json::Null => Ok(HeaderMap::new()),
        Json::Object(entries) => parse_header_entries(entries),
        _ => Err(HeaderObjectError::NotAnObject),
    }
}

/// The headers of the members of a `headers` object; see [`parse_header_object`]. Every family of node headers (an EVM
/// node's own `headers`, a TRON node entry's `headers`, each host's object in `node_headers`) is parsed here, so the
/// names that describe the request itself are refused in one place.
///
/// # Errors
///
/// [`HeaderObjectError::BadName`] or [`HeaderObjectError::BadValue`] as for [`parse_header_object`].
pub fn parse_header_entries(entries: &serde_json::Map<String, Json>) -> Result<HeaderMap, HeaderObjectError> {
    let mut headers = HeaderMap::new();
    for (name, value) in entries {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| HeaderObjectError::BadName)?;
        if REQUEST_NAMES.contains(&name) {
            return Err(HeaderObjectError::BadName);
        }
        let value = value.as_str().ok_or(HeaderObjectError::BadValue)?;
        let mut value = HeaderValue::from_str(value).map_err(|_| HeaderObjectError::BadValue)?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    Ok(headers)
}

/// Why the `node_headers` setting is refused (CRD ch.35 R35.1.18 item 6). The text names `node_headers` only.
#[derive(Clone, Copy, Debug, Display, PartialEq, Eq)]
#[display(
    fmt = "'node_headers' must be an object whose members are bare host names, each with an object of valid HTTP \
           header names and string values that are valid HTTP header values"
)]
pub struct NodeHeadersConfigError;

impl std::error::Error for NodeHeadersConfigError {}

/// The `node_headers` setting of `MM2.json` (CRD ch.35 R35.1.18 item 4): the headers of each host. A secret: its
/// debug form shows `node_headers: <set>` only.
#[derive(Clone)]
pub struct HostHeaders {
    /// Each host name in letter-case-folded form (an IPv6 address without brackets), with its headers, in the order of
    /// the setting.
    hosts: Vec<(String, HeaderMap)>,
}

impl fmt::Debug for HostHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostHeaders")
            .field(NODE_HEADERS_KEY, &format_args!("{SECRET_SET}"))
            .finish()
    }
}

impl HostHeaders {
    /// Reads `node_headers` from the `MM2.json` object `conf`. `Ok(None)` when the key is absent or `null`.
    ///
    /// # Errors
    ///
    /// [`NodeHeadersConfigError`] when the value is not an object, a member name is not a bare host (a DNS name or an
    /// IP address with no scheme, port, path or userinfo), or a member value is not a valid `headers` object.
    pub fn from_conf(conf: &Json) -> Result<Option<Self>, NodeHeadersConfigError> {
        let entries = match conf.get(NODE_HEADERS_KEY) {
            None | Some(Json::Null) => return Ok(None),
            Some(Json::Object(entries)) => entries,
            Some(_) => return Err(NodeHeadersConfigError),
        };
        let hosts = entries
            .iter()
            .map(|(host, headers)| {
                let host = bare_host(host).ok_or(NodeHeadersConfigError)?;
                let headers = parse_header_object(headers).map_err(|_| NodeHeadersConfigError)?;
                Ok((host, headers))
            })
            .collect::<Result<_, _>>()?;
        Ok(Some(HostHeaders { hosts }))
    }

    /// Adds to `headers` every header of the hosts that match `url` whose name `headers` does not hold yet. A host
    /// matches when `url` is `https` and its host equals the host name, letter case ignored.
    fn add_to(&self, url: &str, headers: &mut HeaderMap) {
        let Some(host) = https_host(url) else {
            return;
        };
        for (name, value) in self
            .hosts
            .iter()
            .filter(|(known, _)| *known == host)
            .flat_map(|(_, host_headers)| host_headers)
        {
            if !headers.contains_key(name) {
                headers.insert(name.clone(), value.clone());
            }
        }
    }
}

/// The headers of the node `url`: the headers of its own entry, `own`, and after them the headers `node_headers` gives
/// its host, for each name the own entry does not set (CRD ch.35 R35.1.18 item 4).
pub fn node_request_headers(url: &str, own: HeaderMap, host_headers: Option<&HostHeaders>) -> HeaderMap {
    let mut headers = own;
    if let Some(host_headers) = host_headers {
        host_headers.add_to(url, &mut headers);
    }
    headers
}

/// The letter-case-folded host of `url` when its scheme is `https` (letter case ignored), an IPv6 address without its
/// brackets; `None` for any other URL. The userinfo of a URL is never taken for its host.
pub fn https_host(url: &str) -> Option<String> {
    let uri = http::Uri::from_str(url).ok()?;
    if !uri.scheme_str()?.eq_ignore_ascii_case("https") {
        return None;
    }
    let host = uri.host()?;
    let host = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);
    Some(host.to_ascii_lowercase())
}

/// The letter-case-folded form of a bare host name: a DNS name (labels of ASCII letters, digits, `-` and `_`,
/// separated by single dots) or an IP address (an IPv6 address with or without brackets, kept without them). `None`
/// for anything else, such as a name with a scheme, a port, a path or userinfo.
fn bare_host(name: &str) -> Option<String> {
    if Ipv4Addr::from_str(name).is_ok() {
        return Some(name.to_owned());
    }
    let unbracketed = name
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(name);
    if Ipv6Addr::from_str(unbracketed).is_ok() {
        return Some(unbracketed.to_ascii_lowercase());
    }
    let is_label =
        |label: &str| !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if name.split('.').all(is_label) {
        Some(name.to_ascii_lowercase())
    } else {
        None
    }
}

/// The headers every request to one node carries, as a node list holds them (CRD ch.35 R35.1.18 item 2). Cloning
/// shares them. A secret: the debug form is `<set>` or `<none>`, never a header name or value.
#[derive(Clone, Default)]
pub struct RequestHeaders(Arc<HeaderMap>);

impl RequestHeaders {
    /// The headers.
    pub fn map(&self) -> &HeaderMap { &self.0 }

    /// Whether there is no header.
    pub fn is_empty(&self) -> bool { self.0.is_empty() }
}

impl From<HeaderMap> for RequestHeaders {
    fn from(headers: HeaderMap) -> Self { RequestHeaders(Arc::new(headers)) }
}

impl fmt::Debug for RequestHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.is_empty() { "<none>" } else { SECRET_SET })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A distinctive header name and value, so that a leak can be looked for.
    const NAME: &str = "X-T3564-Probe";
    const VALUE: &str = "T3564-HOST-SECRET";

    fn conf_for(host: &str) -> Json { json!({ "node_headers": { host: { NAME: VALUE, "X-Second": "two" } } }) }

    fn headers_for(url: &str, conf: &Json) -> HeaderMap {
        let host_headers = HostHeaders::from_conf(conf).expect("a valid setting");
        node_request_headers(url, HeaderMap::new(), host_headers.as_ref())
    }

    fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
        headers
            .get(HeaderName::from_bytes(name.as_bytes()).expect("a valid name"))
            .map(|value| value.to_str().expect("visible ASCII").to_owned())
    }

    /// T35.64: the headers of a host go to an `https` node of that host in any letter case and on any port.
    #[test]
    fn t35_64_host_headers_go_to_an_https_node_of_that_host_in_any_case_and_on_any_port() {
        let conf = conf_for("Rpc.Example.org");
        for url in [
            "https://rpc.example.org",
            "https://RPC.EXAMPLE.ORG/v3/key",
            "https://rpc.example.org:8545",
            "HTTPS://rpc.Example.org:443/path?q=1",
        ] {
            let headers = headers_for(url, &conf);
            assert_eq!(
                header_text(&headers, NAME).as_deref(),
                Some(VALUE),
                "the node of the host lacks the header"
            );
            assert_eq!(headers.len(), 2, "the node of the host lacks a header");
        }
        let ip = json!({ "node_headers": { "10.1.2.3": { NAME: VALUE }, "[2001:DB8::1]": { NAME: VALUE } } });
        for url in ["https://10.1.2.3:8545", "https://[2001:db8::1]:8545/x"] {
            assert!(
                !headers_for(url, &ip).is_empty(),
                "the node of an IP host lacks the header"
            );
        }
    }

    /// T35.64: the headers of a host go neither to an `http` node of that host, nor to a node whose host only ends
    /// with, starts with or contains the host name, nor to a URL whose userinfo carries it.
    #[test]
    fn t35_64_host_headers_go_to_no_http_node_no_similar_host_and_no_userinfo() {
        let conf = conf_for("rpc.example.org");
        for url in [
            "http://rpc.example.org",
            "http://rpc.example.org:443",
            "https://evilrpc.example.org",
            "https://a.rpc.example.org",
            "https://rpc.example.org.evil.example",
            "https://rpc.example.orgx",
            "https://xrpc.example.orgx",
            "https://rpc.example.org@evil.example",
            "https://user:rpc.example.org@evil.example",
            "https://evil.example/rpc.example.org",
            "https://evil.example/?h=rpc.example.org",
            "wss://rpc.example.org",
            "not a url",
        ] {
            assert!(
                headers_for(url, &conf).is_empty(),
                "a node outside the host got a header"
            );
        }
    }

    /// T35.64: a node's own header wins per name and the other names of the host are added.
    #[test]
    fn t35_64_own_header_wins_per_name_and_the_other_host_names_are_added() {
        let conf = conf_for("rpc.example.org");
        let host_headers = HostHeaders::from_conf(&conf).expect("a valid setting");
        let own = parse_header_object(&json!({ "x-t3564-PROBE": "OWN-VALUE", "X-Own": "mine" })).expect("valid");
        let headers = node_request_headers("https://rpc.example.org", own, host_headers.as_ref());
        assert_eq!(
            header_text(&headers, NAME).as_deref(),
            Some("OWN-VALUE"),
            "the own header did not win"
        );
        assert_eq!(
            header_text(&headers, "X-Second").as_deref(),
            Some("two"),
            "the host header was not added"
        );
        assert_eq!(
            header_text(&headers, "X-Own").as_deref(),
            Some("mine"),
            "the own header was lost"
        );
        assert_eq!(headers.len(), 3, "a header too many or too few");
        // An `http` node keeps the headers of its own entry and gets nothing from `node_headers`.
        let own = parse_header_object(&json!({ "X-Own": "mine" })).expect("valid");
        let headers = node_request_headers("http://rpc.example.org", own, host_headers.as_ref());
        assert_eq!(headers.len(), 1, "an http node got a host header or lost its own");
    }

    /// T35.64: a setting that is not an object, a host name with a scheme, port, path or userinfo, and an invalid
    /// header each refuse; the error names `node_headers` only.
    #[test]
    fn t35_64_invalid_settings_are_refused_naming_node_headers_only() {
        let refused = [
            json!({ "node_headers": [] }),
            json!({ "node_headers": "T3564-HOST-SECRET" }),
            json!({ "node_headers": 5 }),
            json!({ "node_headers": { "https://rpc.example.org": { NAME: VALUE } } }),
            json!({ "node_headers": { "rpc.example.org:443": { NAME: VALUE } } }),
            json!({ "node_headers": { "rpc.example.org/v3": { NAME: VALUE } } }),
            json!({ "node_headers": { "user@rpc.example.org": { NAME: VALUE } } }),
            json!({ "node_headers": { "": { NAME: VALUE } } }),
            json!({ "node_headers": { "rpc..example.org": { NAME: VALUE } } }),
            json!({ "node_headers": { "rpc.example.org": { "bad name X-T3564-Probe": VALUE } } }),
            json!({ "node_headers": { "rpc.example.org": { NAME: "T3564-HOST-SECRET\r\nInjected: 1" } } }),
            json!({ "node_headers": { "rpc.example.org": { NAME: 5 } } }),
            json!({ "node_headers": { "rpc.example.org": ["T3564-HOST-SECRET"] } }),
        ];
        for conf in refused {
            let err = HostHeaders::from_conf(&conf).expect_err("an invalid setting was accepted");
            let text = err.to_string();
            assert!(text.contains("'node_headers'"), "the error does not name node_headers");
            for secret in ["rpc.example.org", "X-T3564", "x-t3564", VALUE, "Injected"] {
                assert!(!text.contains(secret), "the error repeats a configured string");
            }
        }
        for conf in [
            json!({}),
            json!({ "node_headers": null }),
            json!({ "node_headers": {} }),
        ] {
            HostHeaders::from_conf(&conf).expect("an absent or empty setting is refused");
        }
    }

    /// The four names that describe the request itself, each in two letter cases.
    const REQUEST_NAMES: [&str; 8] = [
        "Host",
        "hOsT",
        "Content-Length",
        "CONTENT-length",
        "Transfer-Encoding",
        "transfer-ENCODING",
        "Connection",
        "CONNECTION",
    ];

    /// T35.63: `Host`, `Content-Length`, `Transfer-Encoding` and `Connection`, letter case ignored, are refused in a
    /// node's own headers object like an invalid name; a near name is still accepted.
    #[test]
    fn t35_63_the_four_request_names_are_refused_in_an_own_headers_object() {
        for name in REQUEST_NAMES {
            assert_eq!(
                parse_header_object(&json!({ "X-Fine": "v", name: "T3563-VALUE" })),
                Err(HeaderObjectError::BadName),
                "a request name was not refused as a bad name"
            );
        }
        for name in [
            "X-Host",
            "Hosts",
            "Host-X",
            "X-Content-Length",
            "Connections",
            "Keep-Alive",
        ] {
            let headers = parse_header_object(&json!({ name: "T3563-VALUE" })).expect("a near name is refused");
            assert_eq!(headers.len(), 1, "a near name was lost");
        }
    }

    /// T35.64: one of the four request names in a headers object of `node_headers` refuses the setting, and the error
    /// names `node_headers` only.
    #[test]
    fn t35_64_the_four_request_names_refuse_node_headers_naming_the_key_only() {
        for name in REQUEST_NAMES {
            let conf = json!({ "node_headers": { "rpc.example.org": { NAME: VALUE, name: "T3564-REQUEST" } } });
            let text = HostHeaders::from_conf(&conf)
                .expect_err("a request name was accepted")
                .to_string();
            assert!(text.contains("'node_headers'"), "the error does not name node_headers");
            for secret in [
                "rpc.example.org",
                "X-T3564",
                VALUE,
                "T3564-REQUEST",
                "length",
                "encoding",
                "connection",
            ] {
                assert!(
                    !text.to_lowercase().contains(&secret.to_lowercase()),
                    "the error repeats a configured string"
                );
            }
        }
        let near = json!({ "node_headers": { "rpc.example.org": { "X-Host": "h", "Hosts": "h" } } });
        assert_eq!(
            headers_for("https://rpc.example.org", &near).len(),
            2,
            "a near name in node_headers was not accepted"
        );
    }

    /// T35.66: the debug forms of the setting and of the headers of a node show `<set>` and no header name or value.
    #[test]
    fn t35_66_debug_forms_of_the_setting_and_the_headers_show_set_only() {
        let host_headers = HostHeaders::from_conf(&conf_for("rpc.example.org"))
            .expect("a valid setting")
            .expect("a setting");
        let headers = RequestHeaders::from(node_request_headers(
            "https://rpc.example.org",
            HeaderMap::new(),
            Some(&host_headers),
        ));
        let text = format!("{host_headers:?} {headers:?}");
        assert!(text.contains("node_headers: <set>"), "the setting does not say <set>");
        for secret in ["rpc.example.org", "X-T3564", "x-t3564", VALUE, "X-Second", "two"] {
            assert!(!text.contains(secret), "a debug form renders a secret");
        }
        assert_eq!(format!("{:?}", RequestHeaders::default()), "<none>");
    }
}
