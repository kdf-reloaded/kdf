//! The read-only `node_status` request (CRD ch.64, status note of 2026-12-19 after D64.3): what each configured node of
//! an active EVM coin can do for a swap, with its health. It sends nothing to any node and changes nothing.
//!
//! A token answers its platform's record, with its own ticker as `coin`. No answer holds a URL, a key or a node's own
//! error text: a node is named by its host-only form and its position in the configured list.

use common::HttpStatusCode;
use derive_more::Display;
use http::StatusCode;
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;

use crate::eth::{EthCoinType, NodeStatus};
use crate::{lp_coinfind_or_err, CoinFindError, MmCoinEnum};

pub type NodeStatusRpcResult<T> = Result<T, MmError<NodeStatusError>>;

#[derive(Deserialize)]
pub struct NodeStatusRequest {
    coin: String,
}

#[derive(Debug, Serialize, Display, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum NodeStatusError {
    /// The ticker is not active.
    NoSuchCoin(String),
    /// The coin is active but is not of a family that answers this request; the data is the coin's ticker.
    #[display(fmt = "The coin {} is not of a family that node_status answers for.", _0)]
    FamilyNotSupported(String),
}

impl HttpStatusCode for NodeStatusError {
    fn status_code(&self) -> StatusCode {
        match self {
            NodeStatusError::NoSuchCoin(_) => StatusCode::NOT_FOUND,
            NodeStatusError::FamilyNotSupported(_) => StatusCode::BAD_REQUEST,
        }
    }
}

impl From<CoinFindError> for NodeStatusError {
    fn from(err: CoinFindError) -> Self { Self::NoSuchCoin(err.to_string()) }
}

/// Answers `node_status`: the record of the coin's EVM nodes, or `NoSuchCoin` for a ticker that is not active and
/// `FamilyNotSupported` for an active coin of another family (a TRON coin included).
pub async fn node_status_rpc(ctx: MmArc, req: NodeStatusRequest) -> NodeStatusRpcResult<NodeStatus> {
    let coin = lp_coinfind_or_err(&ctx, &req.coin).await.map_mm_err()?;
    match coin {
        MmCoinEnum::EthCoin(eth) if matches!(eth.coin_type, EthCoinType::Eth | EthCoinType::Erc20 { .. }) => {
            Ok(eth.node_status())
        },
        _ => MmError::err(NodeStatusError::FamilyNotSupported(req.coin)),
    }
}
