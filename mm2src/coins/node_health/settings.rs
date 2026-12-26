//! The two `MM2.json` keys of the hold length, shared by all coins (CRD ch.64 R64.5).

use serde_json::Value as Json;
use std::fmt;
use std::time::Duration;

/// The first hold of a node, in seconds.
pub const NODE_HOLD_START_KEY: &str = "node_hold_start_s";

/// The longest hold of a node, in seconds.
pub const NODE_HOLD_CAP_KEY: &str = "node_hold_cap_s";

const DEFAULT_START_S: u64 = 20;
const DEFAULT_CAP_S: u64 = 3600;

/// The figures a [`super::NodeHealthBook`] measures its holds by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeHoldSettings {
    /// The first hold of a row (`node_hold_start_s`).
    pub start: Duration,
    /// The longest hold, whatever its reason and whatever time the node names (`node_hold_cap_s`).
    pub cap: Duration,
    /// The least hold after a `slow_down` that names no time, up to the cap. No key sets it (R64.4 item 4).
    pub slow_down: Duration,
}

impl Default for NodeHoldSettings {
    fn default() -> Self { NodeHoldSettings::with_lengths(DEFAULT_START_S, DEFAULT_CAP_S) }
}

impl NodeHoldSettings {
    fn with_lengths(start_s: u64, cap_s: u64) -> NodeHoldSettings {
        NodeHoldSettings {
            start: Duration::from_secs(start_s),
            cap: Duration::from_secs(cap_s),
            slow_down: Duration::from_secs(300),
        }
    }

    /// Reads both keys of the node's configuration. An absent or `null` key takes its default.
    ///
    /// # Errors
    ///
    /// A value that is not a positive integer, or a start above the cap. The launch is refused with it (ch.45 R45.7.1),
    /// so a coin that reads the keys of a running node does not get one.
    pub fn from_conf(conf: &Json) -> Result<NodeHoldSettings, NodeHoldConfError> {
        let start = read_secs(conf, NODE_HOLD_START_KEY)?;
        let cap = read_secs(conf, NODE_HOLD_CAP_KEY)?;
        let (start_s, cap_s) = (start.unwrap_or(DEFAULT_START_S), cap.unwrap_or(DEFAULT_CAP_S));
        if start_s > cap_s {
            // The key the operator set is named; with both set, the start.
            return Err(match (start, cap) {
                (None, Some(cap_s)) => NodeHoldConfError {
                    key: NODE_HOLD_CAP_KEY,
                    value: cap_s.to_string(),
                    reason: format!("the value is below \"{NODE_HOLD_START_KEY}\", which is {start_s}"),
                },
                _ => NodeHoldConfError {
                    key: NODE_HOLD_START_KEY,
                    value: start_s.to_string(),
                    reason: format!("the value is above \"{NODE_HOLD_CAP_KEY}\", which is {cap_s}"),
                },
            });
        }
        Ok(NodeHoldSettings::with_lengths(start_s, cap_s))
    }
}

fn read_secs(conf: &Json, key: &'static str) -> Result<Option<u64>, NodeHoldConfError> {
    match conf.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => match value.as_u64() {
            Some(secs) if secs > 0 => Ok(Some(secs)),
            _ => Err(NodeHoldConfError {
                key,
                value: value.to_string(),
                reason: "the value must be a whole number of seconds above 0".to_owned(),
            }),
        },
    }
}

/// The configuration error of an invalid `node_hold_start_s` or `node_hold_cap_s`: the launch is refused (R64.5). It
/// names the key and repeats the value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeHoldConfError {
    pub key: &'static str,
    value: String,
    reason: String,
}

impl fmt::Display for NodeHoldConfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid value {} for the configuration key \"{}\": {}. Accepted forms: an absent key or null (the default: \
             {} for \"{}\", {} for \"{}\"), or a positive integer, the first key not above the second",
            self.value,
            self.key,
            self.reason,
            DEFAULT_START_S,
            NODE_HOLD_START_KEY,
            DEFAULT_CAP_S,
            NODE_HOLD_CAP_KEY
        )
    }
}

impl std::error::Error for NodeHoldConfError {}
