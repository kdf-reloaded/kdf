//! V2 swap-protocol redeem-script builders (chapter 15).
//!
//! Each function returns the **redeem script** that is wrapped as P2SH
//! on-chain. Branch selection is performed by `OP_IF`/`OP_ELSE` flags
//! pushed by the spender's script-sig.
//!
//! Each `*_secret_hash` input is the swap's one secret hash (CRD ch.15, the
//! status note after R6; ch.51 R72A): 20 bytes (`ripemd160(sha256(secret))`)
//! or 32 bytes (`sha256(secret)`). The builder derives the 20 bytes it pushes
//! before `OP_EQUALVERIFY`: a 20-byte hash unchanged, a 32-byte hash with
//! `ripemd160` once. Either way the script's `OP_HASH160 <push> OP_EQUALVERIFY`
//! check is `OP_HASH160(secret) == ripemd160(sha256(secret))`, so one secret
//! satisfies either width. A secret hash of any other width is refused with an
//! error, and no script is built (CRD ch.15, maintainer decision 1 on the notes
//! after R6 and R30).

use crate::utxo::utxo_common::htlc_hash160_comparator;
use keys::Public;
use primitives::hash::H160;
use script::{Builder, Opcode, Script};

/// The 20 bytes a builder pushes before `OP_EQUALVERIFY` for `secret_hash` (CRD ch.15, the status note after R6).
///
/// A width other than 20 or 32 bytes is refused: the error names the builder and the width, never the bytes.
fn embedded_hash160(builder: &str, secret_hash: &[u8]) -> Result<H160, String> {
    htlc_hash160_comparator(secret_hash).map_err(|_| {
        format!(
            "{}: a secret hash of {} bytes is neither 20 nor 32 bytes",
            builder,
            secret_hash.len()
        )
    })
}

/// Taker funding redeem script (§15.3.1).
///
/// Outer `OP_IF`:
/// - `OP_1`: timelock refund — `<locktime> CLTV DROP <taker_pub> CHECKSIG`
/// - `OP_0`: inner `OP_IF`:
///   - `OP_1`: cooperative co-signature — `<taker_pub> CHECKSIGVERIFY <maker_pub> CHECKSIG`
///   - `OP_0`: secret-reveal refund —
///     `SIZE 32 EQUALVERIFY HASH160 <h160(taker_secret_hash)> EQUALVERIFY <taker_pub> CHECKSIG`
///
/// `h160(..)` is the derivation of `embedded_hash160`: a 20-byte hash unchanged, a 32-byte hash `ripemd160` once.
/// Any other width is an error.
pub fn taker_funding_script(
    locktime: u32,
    taker_secret_hash: &[u8],
    taker_pub: &Public,
    maker_pub: &Public,
) -> Result<Script, String> {
    let secret_h160 = embedded_hash160("taker_funding_script", taker_secret_hash)?;
    Ok(Builder::default()
        .push_opcode(Opcode::OP_IF)
        .push_bytes(&locktime.to_le_bytes())
        .push_opcode(Opcode::OP_CHECKLOCKTIMEVERIFY)
        .push_opcode(Opcode::OP_DROP)
        .push_bytes(taker_pub)
        .push_opcode(Opcode::OP_CHECKSIG)
        .push_opcode(Opcode::OP_ELSE)
        .push_opcode(Opcode::OP_IF)
        .push_bytes(taker_pub)
        .push_opcode(Opcode::OP_CHECKSIGVERIFY)
        .push_bytes(maker_pub)
        .push_opcode(Opcode::OP_CHECKSIG)
        .push_opcode(Opcode::OP_ELSE)
        .push_opcode(Opcode::OP_SIZE)
        .push_bytes(&[32])
        .push_opcode(Opcode::OP_EQUALVERIFY)
        .push_opcode(Opcode::OP_HASH160)
        .push_bytes(&*secret_h160)
        .push_opcode(Opcode::OP_EQUALVERIFY)
        .push_bytes(taker_pub)
        .push_opcode(Opcode::OP_CHECKSIG)
        .push_opcode(Opcode::OP_ENDIF)
        .push_opcode(Opcode::OP_ENDIF)
        .into_script())
}

/// Taker payment redeem script (§15.3.2).
///
/// `OP_IF`:
/// - `OP_1`: timelock refund — `<locktime> CLTV DROP <taker_pub> CHECKSIG`
/// - `OP_0`: cooperative spend revealing maker secret —
///   `SIZE 32 EQUALVERIFY HASH160 <h160(maker_secret_hash)> EQUALVERIFY
///    <taker_pub> CHECKSIGVERIFY <maker_pub> CHECKSIG`
///
/// `h160(..)` is the derivation of `embedded_hash160`: a 20-byte hash unchanged, a 32-byte hash `ripemd160` once.
/// Any other width is an error.
pub fn taker_payment_script(
    locktime: u32,
    maker_secret_hash: &[u8],
    taker_pub: &Public,
    maker_pub: &Public,
) -> Result<Script, String> {
    let secret_h160 = embedded_hash160("taker_payment_script", maker_secret_hash)?;
    Ok(Builder::default()
        .push_opcode(Opcode::OP_IF)
        .push_bytes(&locktime.to_le_bytes())
        .push_opcode(Opcode::OP_CHECKLOCKTIMEVERIFY)
        .push_opcode(Opcode::OP_DROP)
        .push_bytes(taker_pub)
        .push_opcode(Opcode::OP_CHECKSIG)
        .push_opcode(Opcode::OP_ELSE)
        .push_opcode(Opcode::OP_SIZE)
        .push_bytes(&[32])
        .push_opcode(Opcode::OP_EQUALVERIFY)
        .push_opcode(Opcode::OP_HASH160)
        .push_bytes(&*secret_h160)
        .push_opcode(Opcode::OP_EQUALVERIFY)
        .push_bytes(taker_pub)
        .push_opcode(Opcode::OP_CHECKSIGVERIFY)
        .push_bytes(maker_pub)
        .push_opcode(Opcode::OP_CHECKSIG)
        .push_opcode(Opcode::OP_ENDIF)
        .into_script())
}

/// Maker payment redeem script (§15.3.3).
///
/// Outer `OP_IF`:
/// - `OP_1`: timelock refund — `<locktime> CLTV DROP <maker_pub> CHECKSIG`
/// - `OP_0`: inner `OP_IF`:
///   - `OP_1`: taker spends with maker secret —
///     `SIZE 32 EQUALVERIFY HASH160 <h160(maker_secret_hash)> EQUALVERIFY <taker_pub> CHECKSIG`
///   - `OP_0`: maker refunds with taker secret —
///     `SIZE 32 EQUALVERIFY HASH160 <h160(taker_secret_hash)> EQUALVERIFY <maker_pub> CHECKSIG`
///
/// `h160(..)` is the derivation of `embedded_hash160`: a 20-byte hash unchanged, a 32-byte hash `ripemd160` once.
/// Any other width, of either hash, is an error.
pub fn maker_payment_script(
    locktime: u32,
    maker_secret_hash: &[u8],
    taker_secret_hash: &[u8],
    maker_pub: &Public,
    taker_pub: &Public,
) -> Result<Script, String> {
    let maker_h160 = embedded_hash160("maker_payment_script", maker_secret_hash)?;
    let taker_h160 = embedded_hash160("maker_payment_script", taker_secret_hash)?;
    Ok(Builder::default()
        .push_opcode(Opcode::OP_IF)
        .push_bytes(&locktime.to_le_bytes())
        .push_opcode(Opcode::OP_CHECKLOCKTIMEVERIFY)
        .push_opcode(Opcode::OP_DROP)
        .push_bytes(maker_pub)
        .push_opcode(Opcode::OP_CHECKSIG)
        .push_opcode(Opcode::OP_ELSE)
        .push_opcode(Opcode::OP_IF)
        .push_opcode(Opcode::OP_SIZE)
        .push_bytes(&[32])
        .push_opcode(Opcode::OP_EQUALVERIFY)
        .push_opcode(Opcode::OP_HASH160)
        .push_bytes(&*maker_h160)
        .push_opcode(Opcode::OP_EQUALVERIFY)
        .push_bytes(taker_pub)
        .push_opcode(Opcode::OP_CHECKSIG)
        .push_opcode(Opcode::OP_ELSE)
        .push_opcode(Opcode::OP_SIZE)
        .push_bytes(&[32])
        .push_opcode(Opcode::OP_EQUALVERIFY)
        .push_opcode(Opcode::OP_HASH160)
        .push_bytes(&*taker_h160)
        .push_opcode(Opcode::OP_EQUALVERIFY)
        .push_bytes(maker_pub)
        .push_opcode(Opcode::OP_CHECKSIG)
        .push_opcode(Opcode::OP_ENDIF)
        .push_opcode(Opcode::OP_ENDIF)
        .into_script())
}
