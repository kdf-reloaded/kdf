//! A small bchd node for the SLP tests. It listens on 127.0.0.1, speaks gRPC-Web over HTTP/1.1 and answers the three
//! calls the product makes, from what the FORSLP regtest node holds: it validates the SLP transactions on its own and
//! refuses what is not valid.

use crate::docker_tests::docker_tests_common::CoinDockerOps;
use crate::docker_tests::BchDockerOps;
use chain::OutPoint;
use coins::utxo::rpc_clients::UtxoRpcClientOps;
use coins::utxo::slp::{parse_slp_script, SlpTransaction};
use coins::utxo::UtxoTx;
use futures01::Future;
use http::header::CONTENT_TYPE;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use primitives::hash::H256;
use prost::Message;
use script::Script;
use serialization::deserialize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::runtime::Runtime;

/// The messages of `coins/utxo/bchrpc.proto` that the server reads and writes, with the fields the product uses. The
/// module generated from that file is private to `coins`, which does not export it only for a test.
pub mod pb {
    /// `GetBlockchainInfoResponse.bitcoin_net` of a regtest node.
    pub const REGTEST: i32 = 1;

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct GetBlockchainInfoResponse {
        #[prost(int32, tag = "1")]
        pub bitcoin_net: i32,
        #[prost(int32, tag = "2")]
        pub best_height: i32,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Query {
        #[prost(bytes = "vec", tag = "1")]
        pub prev_out_hash: Vec<u8>,
        #[prost(uint32, tag = "2")]
        pub prev_out_vout: u32,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct GetSlpTrustedValidationRequest {
        #[prost(message, repeated, tag = "1")]
        pub queries: Vec<Query>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ValidityResult {
        #[prost(bytes = "vec", tag = "1")]
        pub prev_out_hash: Vec<u8>,
        #[prost(uint32, tag = "2")]
        pub prev_out_vout: u32,
        #[prost(bytes = "vec", tag = "3")]
        pub token_id: Vec<u8>,
        /// A member of the oneof `validity_result_type`; `optional` has the same encoding.
        #[prost(uint64, optional, tag = "6")]
        pub v1_token_amount: Option<u64>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct GetSlpTrustedValidationResponse {
        #[prost(message, repeated, tag = "1")]
        pub results: Vec<ValidityResult>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct CheckSlpTransactionRequest {
        #[prost(bytes = "vec", tag = "1")]
        pub transaction: Vec<u8>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct CheckSlpTransactionResponse {
        #[prost(bool, tag = "1")]
        pub is_valid: bool,
        #[prost(string, tag = "2")]
        pub invalid_reason: String,
        #[prost(int32, tag = "3")]
        pub best_height: i32,
    }
}

/// One compression flag byte and four bytes of length before each gRPC-Web frame.
const GRPC_HEADER_SIZE: usize = 5;

/// The running server; it stops when the value is dropped.
pub struct RegtestBchd {
    url: String,
    node: Arc<BchdNode>,
    _runtime: Runtime,
}

impl RegtestBchd {
    pub fn start() -> RegtestBchd {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        let node = Arc::new(BchdNode {
            ops: BchDockerOps::from_ticker("FORSLP"),
            readiness_checks: AtomicUsize::new(0),
            validated_outputs: AtomicUsize::new(0),
            validated_payments: AtomicUsize::new(0),
            valid_transactions: AtomicUsize::new(0),
        });
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let server_node = node.clone();
        runtime.spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let node = server_node.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req| serve(node.clone(), req));
                    if let Err(e) = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await {
                        log!({ "regtest bchd: connection error {}", e });
                    }
                });
            }
        });
        RegtestBchd {
            url,
            node,
            _runtime: runtime,
        }
    }

    pub fn url(&self) -> &str { &self.url }

    /// How many `GetBlockchainInfo` calls were answered.
    pub fn readiness_checks(&self) -> usize { self.node.readiness_checks.load(Ordering::SeqCst) }

    /// How many outputs `GetSlpTrustedValidation` confirmed as outputs of a token.
    pub fn validated_outputs(&self) -> usize { self.node.validated_outputs.load(Ordering::SeqCst) }

    /// How many of [`RegtestBchd::validated_outputs`] pay to a script hash: these are the swap payments, every other
    /// token output of the tests pays to a public key hash.
    pub fn validated_payments(&self) -> usize { self.node.validated_payments.load(Ordering::SeqCst) }

    /// How many transactions `CheckSlpTransaction` found valid.
    pub fn valid_transactions(&self) -> usize { self.node.valid_transactions.load(Ordering::SeqCst) }
}

/// Answers one request. A refused one gets no message, only a gRPC status other than 0 in the headers.
async fn serve(node: Arc<BchdNode>, req: Request<Incoming>) -> Result<Response<Full<Bytes>>, hyper::Error> {
    let path = req.uri().path().to_owned();
    let body = req.into_body().collect().await?.to_bytes();
    let call = path.clone();
    // The node is asked with blocking calls.
    let answer = tokio::task::spawn_blocking(move || node.answer(&call, &body))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    let response = Response::builder().header(CONTENT_TYPE, "application/grpc-web");
    let response = match answer {
        Ok(message) => {
            let mut frames = Vec::new();
            for (flag, content) in [(0u8, message.as_slice()), (0x80, b"grpc-status:0\r\n".as_slice())] {
                frames.push(flag);
                frames.extend_from_slice(&(content.len() as u32).to_be_bytes());
                frames.extend_from_slice(content);
            }
            response.body(Full::from(frames))
        },
        Err(e) => {
            log!({ "regtest bchd: {} refused: {}", path, e });
            response.header("grpc-status", "3").body(Full::default())
        },
    };
    Ok(response.expect("the headers are valid"))
}

struct BchdNode {
    ops: BchDockerOps,
    readiness_checks: AtomicUsize,
    validated_outputs: AtomicUsize,
    validated_payments: AtomicUsize,
    valid_transactions: AtomicUsize,
}

impl BchdNode {
    fn answer(&self, path: &str, body: &[u8]) -> Result<Vec<u8>, String> {
        let request = body.get(GRPC_HEADER_SIZE..).ok_or("the request has no gRPC-Web frame")?;
        match path {
            "/pb.bchrpc/GetBlockchainInfo" => {
                let info = pb::GetBlockchainInfoResponse {
                    bitcoin_net: pb::REGTEST,
                    best_height: self.best_height()?,
                };
                self.readiness_checks.fetch_add(1, Ordering::SeqCst);
                Ok(info.encode_to_vec())
            },
            "/pb.bchrpc/GetSlpTrustedValidation" => {
                let request = pb::GetSlpTrustedValidationRequest::decode(request).map_err(|e| e.to_string())?;
                // One output that is not valid refuses the whole request, there is no partial answer.
                let results = request
                    .queries
                    .into_iter()
                    .map(|query| self.validate(query))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(pb::GetSlpTrustedValidationResponse { results }.encode_to_vec())
            },
            "/pb.bchrpc/CheckSlpTransaction" => {
                let request = pb::CheckSlpTransactionRequest::decode(request).map_err(|e| e.to_string())?;
                let tx: UtxoTx = deserialize(request.transaction.as_slice()).map_err(|e| format!("{:?}", e))?;
                let invalid_reason = self.why_invalid(&tx)?;
                if invalid_reason.is_none() {
                    self.valid_transactions.fetch_add(1, Ordering::SeqCst);
                }
                let response = pb::CheckSlpTransactionResponse {
                    is_valid: invalid_reason.is_none(),
                    invalid_reason: invalid_reason.unwrap_or_default().to_owned(),
                    best_height: self.best_height()?,
                };
                Ok(response.encode_to_vec())
            },
            _ => Err("unknown call".to_owned()),
        }
    }

    fn validate(&self, query: pb::Query) -> Result<pb::ValidityResult, String> {
        if query.prev_out_hash.len() != 32 {
            return Err("a transaction hash has 32 bytes".to_owned());
        }
        let outpoint = OutPoint {
            hash: query.prev_out_hash.as_slice().into(),
            index: query.prev_out_vout,
        };
        let (token_id, amount) = self
            .token_of_output(&outpoint)?
            .ok_or_else(|| format!("{:?} is not a valid output of an SLP token", outpoint))?;
        self.validated_outputs.fetch_add(1, Ordering::SeqCst);
        let output = &self.transaction(&outpoint.hash)?.outputs[outpoint.index as usize];
        if Script::from(output.script_pubkey.clone()).is_pay_to_script_hash() {
            self.validated_payments.fetch_add(1, Ordering::SeqCst);
        }
        Ok(pb::ValidityResult {
            prev_out_hash: query.prev_out_hash,
            prev_out_vout: query.prev_out_vout,
            token_id: token_id.as_slice().to_vec(),
            v1_token_amount: Some(amount),
        })
    }

    /// Why `tx` must not be broadcast, `None` when it is fine: it has to be an SLP SEND transaction that moves exactly
    /// the tokens of its inputs to outputs it has.
    fn why_invalid(&self, tx: &UtxoTx) -> Result<Option<&'static str>, String> {
        let Some(SlpTransaction::Send { token_id, amounts }) = slp_message(tx) else {
            return Ok(Some("not an SLP SEND transaction"));
        };
        if amounts.len() >= tx.outputs.len() {
            return Ok(Some("the transaction has fewer outputs than token amounts"));
        }
        let inputs = self.tokens_of_inputs(tx)?;
        if inputs.iter().any(|(input_token, _)| *input_token != token_id) {
            return Ok(Some("the transaction burns another token"));
        }
        if sum(inputs.iter().map(|(_, amount)| *amount)) != sum(amounts) {
            return Ok(Some("the token amounts of the inputs and the outputs differ"));
        }
        Ok(None)
    }

    /// The token id and the amount that the output holds by the rules of SLP token type 1, `None` when it holds none.
    /// The amounts of a SEND transaction count only when its own inputs hold that many tokens, which follows the token
    /// back to its GENESIS transaction.
    fn token_of_output(&self, outpoint: &OutPoint) -> Result<Option<(H256, u64)>, String> {
        let tx = self.transaction(&outpoint.hash)?;
        let index = outpoint.index as usize;
        if index == 0 || index >= tx.outputs.len() {
            return Ok(None);
        }
        match slp_message(&tx) {
            Some(SlpTransaction::Send { token_id, amounts }) => {
                let amount = match amounts.get(index - 1) {
                    Some(amount) if *amount > 0 => *amount,
                    _ => return Ok(None),
                };
                let inputs = self.tokens_of_inputs(&tx)?;
                let own_inputs = inputs.iter().filter(|(input_token, _)| *input_token == token_id);
                let covered = sum(own_inputs.map(|(_, amount)| *amount)) >= sum(amounts);
                Ok(covered.then_some((token_id, amount)))
            },
            Some(SlpTransaction::Genesis(_)) if index == 1 => {
                // The minted quantity is the last eight bytes of the script; `coins` does not export the field.
                let script = &tx.outputs[0].script_pubkey;
                let quantity = script[script.len() - 8..].try_into().expect("eight bytes");
                Ok(Some((tx.hash().reversed(), u64::from_be_bytes(quantity))))
            },
            Some(SlpTransaction::Mint { .. }) => Err("MINT transactions are not supported".to_owned()),
            Some(SlpTransaction::Genesis(_)) | None => Ok(None),
        }
    }

    fn tokens_of_inputs(&self, tx: &UtxoTx) -> Result<Vec<(H256, u64)>, String> {
        tx.inputs
            .iter()
            .filter_map(|input| self.token_of_output(&input.previous_output).transpose())
            .collect()
    }

    fn transaction(&self, hash: &H256) -> Result<UtxoTx, String> {
        let bytes = self
            .ops
            .native_client()
            .get_transaction_bytes(&hash.reversed().into())
            .wait()
            .map_err(|e| e.to_string())?;
        deserialize(bytes.0.as_slice()).map_err(|e| format!("{:?}", e))
    }

    fn best_height(&self) -> Result<i32, String> {
        let height = self.ops.native_client().get_block_count().wait().map_err(|e| e.to_string())?;
        i32::try_from(height).map_err(|e| e.to_string())
    }
}

/// The SLP message in the first output of `tx`, if it has one.
fn slp_message(tx: &UtxoTx) -> Option<SlpTransaction> {
    let script = &tx.outputs.first()?.script_pubkey;
    parse_slp_script(script).ok().map(|details| details.transaction)
}

fn sum(amounts: impl IntoIterator<Item = u64>) -> u128 { amounts.into_iter().map(u128::from).sum() }
