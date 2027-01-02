# 49. Withdrawal task path

**Status:** driving-spec.

## 49.1 Scope

This chapter covers the withdrawal JSON-RPC surface for the direct `withdraw`
method and the task family under `task::withdraw::*`.

The direct `withdraw` method returns a completed transaction payload when the
operation completes in the request/response round trip. The task family uses the
standard mmrpc 2.0 task pattern: `init` returns a `task_id`, `status` returns a
task-status object, `user_action` supplies hardware-wallet input when requested,
and `cancel` aborts an in-flight task.

## 49.2 Init request and sender selection

R49.1. `task::withdraw::init` shall accept the canonical withdrawal request
object used by the direct `withdraw` method. The common request fields are:

- `coin` (string, required) -- source coin ticker.
- `to` (string, required) -- destination address.
- `from` (object, optional) -- wallet-family sender selector; see R49.2.
- `amount` -- requested withdrawal amount when `max` is false.
- `max` (boolean, optional, default false) -- request a full spendable-balance
  withdrawal.
- `fee` (object, optional) -- coin-family fee descriptor.

Coin families may bind additional public fields already accepted by the shared
withdrawal request, such as memo, broadcast, protocol-channel, or expiry
controls. The task endpoint shall not add a second withdrawal-specific request
shape.

> **Fee-rail selector (pointer, 2026-11-08).** The optional `fee_method`
> (`native` | `gasless` | `auto`) and `gasless` fields of the shared request,
> the gasless fee-details shape, the gasless task progress phases and the
> nested gasless error family under the shared withdraw error are bound by
> [Chapter 63](63-tron-gasfree-fee-delegation.md) §63.3.4–§63.3.6 and §63.9.
> They are inert for every non-Tron coin. Chapter 63 passed the KDF Dirty Gate
> on 2026-11-08.

> *Status note (2026-11-20), the fee-rail members as built (clean side).* The
> shared request has the optional members `fee_method` and `gasless`, and the
> structured withdrawal error has the arm `Gasless`, whose `error_data` is an
> object with its own `error_type` (chapter 63 §63.9.1). The direct `withdraw`
> method and `task::withdraw::init` check the two members right after the coin
> is found: on a coin that is not a TRON coin `fee_method` `gasless` or `auto`
> answers `Gasless`/`Unavailable` (HTTP 503), and on every coin `gasless`
> options without one of those two values answer `InvalidFeePolicy` (HTTP
> 400). On the task route the `init` call itself answers both. A request
> without the two members is served as before. The task status vocabulary
> gained `FetchingGaslessQuote` and `SigningGaslessAuthorization` (chapter 63
> §63.3.6). TRON stays switched off, so only the two refusals can be met
> today.

> *Status note (2026-11-20, Reloaded-original), TRON switched on.* The last
> sentence of the note above describes the tree before TRON activation was
> switched on ([Chapter 21](21-tron-integration.md) D6 and its status note of
> this date). With it on, a request for an activated TRC20 token reaches the
> sign-only gasless rail of chapter 63 §63.8A, and the two task progress
> values can be met.

> **The `fee` descriptor's EVM forms (cross-reference).** The descriptor is a
> single enumeration shared by every coin family, tagged by a `type` member.
> Its EVM forms, the rule for an absent descriptor, the gas-limit estimation
> that follows, and the envelope type the resolved form implies are bound by
> [Chapter 57](57-evm-fee-inputs.md) §57.7, which also records that reloaded
> accepts only the legacy EVM form today and that the enumeration is missing
> the Cosmos-family form entirely. This chapter binds the request's shape and
> the task lifecycle around it, not the per-family fee semantics. The two
> Cosmos-family forms -- the explicit one of the released reference and the
> priority one of an unmerged reference draft -- are bound in §49.2A (gated
> text; passed the KDF Dirty Gate on 2026-11-08), with their arithmetic in
> [Chapter 18](18-tendermint-ibc-htlc.md) §18.6B.
>
> *As built 2026-11-09 (clean-side note): implemented; see the As-built note of §49.2A.*

R49.2. When `from` is present, it shall be an HD-address selector in exactly one
of these public JSON wire forms:

- Address-id form:

```json
{
  "account_id": 0,
  "chain": "External",
  "address_id": 0
}
```

- Derivation-path form:

```json
{
  "derivation_path": "m/44'/0'/0'/0/0"
}
```

The address-id form uses `account_id` and `address_id` as unsigned integers.
The `chain` value shall be the public BIP-44 chain discriminant `External` or
`Internal`. The derivation-path form shall identify a full standard HD address
path for the activated coin. A selector with a mismatched coin type, mismatched
coin path, unknown account, unsupported chain, or address that is not activated
for withdrawal shall fail the withdrawal with a structured withdrawal error.

R49.3. For Iguana or other legacy single-key wallet activations, `from` shall be
omitted. If a single-key wallet receives an explicit `from` selector, the
withdrawal shall fail with a structured withdrawal error whose public
discriminant identifies an unexpected sender selector. The server shall not
silently ignore an explicit `from` on a single-key wallet.

R49.4. For HD UTXO-family withdrawals, on `task::withdraw::init` and on the
direct `withdraw` method alike, `from` selects the sender. If `from` is
present, the implementation shall resolve it to the selected activated HD
address and use that address as the only withdrawal sender. If `from` is
omitted, the withdrawal shall use the coin's activated address as the only
withdrawal sender. That is the address at the activation's `path_to_address`,
by default account `0`, chain `External`, address `0`, the same address the
coin's swaps use (chapter 05 §5.12C R42). Under the hardware-wallet policy,
which does not honor `path_to_address` (chapter 55 §55.5), the default stays
account `0`, chain `External`, address `0`. *(Amended 2026-11-04 and
2026-11-06; see the divergence note.)*

> **Reloaded divergence (2026-11-04).** Until this amendment R49.4 required an
> omitted `from` to fail with a structured error saying that no sender address
> was supplied. Reloaded has used the enabled address instead since 0.1.x, so
> that a wallet client whose withdraw preview omits `from` works. The divergence
> from GLEEC KDF, which rejects an omitted `from`, is recorded in
> [`RELOADED_VS_GLEEC.md`](../../RELOADED_VS_GLEEC.md). The maintainer kept it
> on 2026-11-04 (decision BY in plan
> [`hd-key-unification`](../plans/hd-key-unification.md)); no switch is
> planned. On 2026-11-06 the maintainer set the default sender to the coin's
> activated address, the address at `path_to_address` (decision CU). Before,
> it was always account `0`, chain `External`, address `0`; the two differ
> only for a non-default `path_to_address`. The direct `withdraw` method
> serves an HD UTXO wallet in the same way: with `from` as at the reference,
> and without `from` like the task route (decision BZ, plan item H5).

> **Reference behavior (passed the KDF Dirty Gate on 2026-11-04, measure
> 0.01; Spec Reader 2026-11-04, rows `v2.6.0-beta` and `v3.0.0-beta` of
> chapter 02 §2.15A, identical at both).** The reference fails an HD
> UTXO-family withdrawal that omits `from` with the structured error whose
> discriminant says the sender address was not found (`FromAddressNotFound`,
> R49.27a), on the task route **and** on the direct `withdraw` method, which
> share one sender-resolution step; with `from` present, both routes sign
> with the key derived at the selected address's path and return change to
> that address. **Compatibility (this repository; not corpus-sourced):**
> when `from` is absent, Reloaded uses the coin's activated address on both
> routes, where the reference fails. This is a documented divergence,
> recorded in `RELOADED_VS_GLEEC.md`, in the 0.1.x interoperability note for
> the Komodo DeFi wallet, and in the CHANGELOG. R49.4 states that default
> since 2026-11-04 (plan [`hd-key-unification`](../plans/hd-key-unification.md)
> item H0). The maintainer kept it as a divergence on that date (decision BY)
> and set the address on 2026-11-06 (decision CU). Plan item H5 serves the
> direct method with `from`, as the reference does, and without `from` the
> same way as the task route (decision BZ).

> **As built (2026-11-07, clean-side record).** Plan item H5.1.
> `MmCoin::withdraw` of the UTXO standard coin and QTUM calls
> `utxo_common::withdraw_with_hd_sender`. Under a software HD key policy with
> an HD derivation method it builds
> `StandardUtxoWithdraw::new_with_hd_sender`. Every other coin keeps the
> single-key `StandardUtxoWithdraw::new`, including a coin under the Trezor
> policy (which answers as before, with the internal error that the Iguana key
> is unavailable, and uses no device) and BCH. The sender comes from
> `resolve_withdraw_sender`, which both this route and `InitUtxoWithdraw::new`
> call. It calls `get_withdraw_sender_address` → `get_withdraw_hd_sender`, the
> single place that decides `from` and the default. The key that signs is
> derived at the sender's path by `hd_sender_key_pair`, which the task route's
> HD signing arm also uses, and the change returns to the sender. Without
> `from`, under a software HD policy, the sender is `enabled_hd_address_info`,
> the address at `path_to_address` with its full path; if its account is not
> held, the answer is `FromAddressNotFound`. Under the Trezor policy it stays
> account `0`, chain `External`, address `0`. BCH has no HD policy in this
> repository (its activation always builds the Iguana key), so it is not
> served under HD here (plan item H7). Tests, in module
> `utxo_tests::hd_coin_swap_key_tests::direct_withdraw`:
> - T49.3 and T49.4:
>   `t49_3_direct_address_id_selector_spends_from_that_activated_address`,
>   `t49_4_direct_derivation_path_selector_resolves_to_the_same_sender`.
> - T49.5: `t49_5_direct_without_from_default_path_spends_from_address_zero`,
>   `t49_5_direct_without_from_non_default_path_spends_from_that_address`,
>   `t49_5_the_shared_sender_step_without_from_is_the_activated_address`,
>   `t49_5_trezor_policy_default_is_unchanged_and_the_direct_route_does_not_sign_with_a_device`,
>   `t49_5_direct_without_from_and_a_missing_activated_account_answers_from_address_not_found`.
> - T49.6: `t49_6_direct_unknown_account_answers_unknown_account`,
>   `t49_6_direct_address_not_activated_answers_unexpected_from_address`,
>   `t49_6_direct_mismatched_coin_type_answers_unexpected_from_address`.
> - QTUM: `qtum_direct_withdraw_with_from_spends_from_the_selected_address`.

R49.5. EVM-family software-HD native-coin and fungible-token withdrawals shall
be supported through both direct `withdraw` and `task::withdraw::init`. When
`from` is omitted, both paths shall use the activated software key/address for
balance checks, nonce selection, signing, and the completed transaction's
sender. When `from` is present, both paths shall resolve it as an HD address
selector and use the selected activated HD address and derived key instead.

*Status note (2026-11-19), the token half of R49.5 (passed the KDF Dirty
Gate).* §49.2.1 records the reference contract for an ERC-20 token under HD.
The token's `from` is resolved against its platform's HD wallet (R49.34),
and the platform's HD address methods list every activated token
(R49.32). In this repository a token activated on an HD platform refuses
`from` on both routes, so R49.5 and T49.9 are not met for a token obtained
through the public activation RPCs (the Reloaded status note of §49.2.1).
The sentences of R49.5 above are unchanged.

R49.6. EVM-family Trezor/hardware-wallet native-coin and ERC20-like fungible
token withdrawals shall be supported through `task::withdraw::init`. The direct
legacy `withdraw` method is not required to support Trezor user-action signing;
clients that need Trezor PIN, passphrase, or device-confirmation handling shall
use the task path.

R49.7. For an EVM-family Trezor/hardware-wallet task withdrawal with `from`
omitted, the task shall use the enabled HD address and derivation path already
associated with the activated wallet. That address shall be used as the sender
for balance checks, nonce selection, hardware-wallet signing, and the completed
transaction's `from` field. Unless activation has selected a different enabled
address, the default enabled HD address is the address-id tuple `account_id: 0`,
`chain: External`, `address_id: 0`.

R49.8. For an EVM-family Trezor/hardware-wallet task withdrawal with `from`
present, the task shall resolve `from` as an HD address selector according to
R49.2. The selected activated HD address shall be used as the sender for
balance checks and nonce selection, and the selected derivation path shall be
used for hardware-wallet signing. The completed transaction-details object
shall report the selected sender in `from`. A selector that cannot be resolved
to an activated compatible EVM HD address shall fail the task with a structured
withdrawal error.

R49.9. TRON-family withdrawals are out of scope for the EVM Trezor task-signing
path. If a TRON-family coin or TRC20-like token is activated with a
Trezor/hardware-wallet signing policy and submitted through
`task::withdraw::init`, the task shall fail with a structured unsupported
withdrawal error and shall not enter a Trezor signing user-action flow.

*Status note (2026-11-17), `task::withdraw` takes TRON (PR #405).* The EVM-family
check of `task::withdraw::init` no longer refuses a TRX or TRC20 coin as
`CoinDoesntSupportInitWithdraw`: for a key-local signing policy the task takes the
TRON withdraw pipeline of chapter 21 (R21.10B.7 "Routes"). The refusals above
stay in front of it: a hardware-wallet coin is refused with the unsupported
withdrawal error before any device exchange (R49.9), and the MetaMask policy
with the unsupported error of R47.5.6a. TRON coins activate under neither policy
(chapter 21 D21.10B.3 (b)), so those refusals are defensive.

Implementation status. The EVM Trezor task-withdraw signing path specified by
R49.6 through R49.9 and T49.8 through T49.11, and the PIN/passphrase user-action
contract of R49.18/R49.22 (T49.20 through T49.22), are implemented in reloaded
and validated end-to-end against a Trezor emulator (see chapter 50 and the
`trezor-emulator-tests` acceptance suite). Software-HD EVM withdrawal support is
also implemented. EVM coin *activation* under the Trezor hardware
`priv_key_policy` (obtaining a Trezor-policy EVM coin via `task::enable_eth`,
ch. 35 R35.1.4 / R35.3.2, ch. 50 R50.1-R50.4) is also implemented and
emulator-validated, so the Trezor EVM withdraw path is now reachable through the
public activation RPC.

R49.10. `task::withdraw::init` shall return only the standard task-init response:

- `task_id` (integer) -- identifier for subsequent `status`, `user_action`, and
  `cancel` calls.

No transaction payload shall be returned by `init`.

T49.1. Start a single-key withdrawal task without `from`. The init call shall
return `task_id`, and the task shall proceed to a status result other than a
sender-selector validation failure.

T49.2. Start a single-key withdrawal task with either accepted `from` wire form.
The task shall reject the request with a structured withdrawal error indicating
an unexpected sender selector.

T49.3. Start an HD UTXO-family withdrawal task with an address-id selector for
an activated external address. The task shall use that address as the sender.

T49.4. Start an HD UTXO-family withdrawal task with a derivation-path selector
that resolves to the same activated address as T49.3. The task shall use the
same sender address.

T49.5. Start an HD UTXO-family withdrawal without `from`, on
`task::withdraw::init` and on the direct `withdraw` method. Each shall use the
coin's activated address (R49.4) as the sender:
- account `0`, chain `External`, address `0` for a coin activated with the
  default `path_to_address`;
- for a coin activated with a non-default `path_to_address` (for example
  account `0`, chain `External`, address `1`), that address and not address
  `0`.

*(Amended 2026-11-04 and 2026-11-06, R49.4.)* This tests the documented
divergence of R49.4 (decisions BY, BZ and CU). The reference fails the same
request (the reference-behavior note under R49.4).

T49.6. Start an HD withdrawal task with a selector for an unknown account, a
mismatched coin path, or an address that has not been activated. The task shall
reach a terminal error status whose public withdrawal-error discriminant
identifies an invalid or unexpected sender selector.

T49.7. Start EVM-family software-HD withdrawals without `from` through both the
direct `withdraw` method and `task::withdraw::init`. Each withdrawal shall use
the activated software key/address as the sender. Repeat the task withdrawal
with a valid `from` selector for a different activated HD address; the task
shall use the selected address.

T49.8. Start an EVM-family Trezor/hardware-wallet native-coin withdrawal task
without `from`. The init call shall return `task_id`. The task shall sign with
the enabled HD address and derivation path associated with the activated wallet,
and successful terminal status shall return a transaction-details object whose
`from` contains that enabled address and whose `tx_hex` and `tx_hash` are
present.

T49.9. Start an EVM-family Trezor/hardware-wallet ERC20-like fungible-token
withdrawal task with a valid `from` derivation-path selector for a non-default
activated HD address. The task shall sign with the selected derivation path, and
successful terminal status shall return a transaction-details object whose
`from` contains the selected address and whose `tx_hex` and `tx_hash` are
present.

T49.10. Start an EVM-family Trezor/hardware-wallet withdrawal task with a valid
address-id selector that resolves to the same sender as a derivation-path
selector. Both selectors shall result in the same sender address and successful
transaction-details field contract.

T49.11. Start a TRON-family native or TRC20-like token withdrawal task under a
Trezor/hardware-wallet signing policy. The task shall reach a terminal
structured unsupported withdrawal error and shall not require a Trezor PIN or
passphrase user action.

### 49.2.1 EVM HD: token balances in the HD address methods and the token `from` selector (reference behavior)

> **Provenance status: passed the KDF Dirty Gate on 2026-11-19, measure 0.02**
> (chapter 01 R40; attestation in the Provenance Footer). This subsection was
> written by the
> dirty-side specification author on 2026-11-19 (Spec Reader round 0.5.0-15)
> under the two-team procedure of chapter 01 §1.4A, from the rows
> `v2.6.0-beta`, `v3.0.0-beta` and `main (as of 2026-10-07)` of chapter 02
> §2.15A, and from this repository's own tree. Every reference statement
> below holds **identically at all three rows**; the source tree of the third
> row equals that of `v3.0.0-beta`. It edits no sentence of R49.5, R49.7,
> R49.8 or T49.9, which it completes. Its rules continue this chapter's
> sequence (R49.32 onward) although they sit before §49.2A.

R49.32. *Balance maps of the HD address methods on an EVM platform
(reference contract).* For an EVM platform activated with an HD wallet --
the software global-HD login and the `Trezor` policy alike -- the following
answers carry, per address, a balance map keyed by ticker whose values are
`{spendable, unspendable}` with `unspendable` always `0`:
`get_new_address` and `task::get_new_address::init` (the `balance` of
`new_address`); `account_balance` (each entry of `addresses`, and
`page_balance`); `task::account_balance::init` (each entry of `addresses`,
and `total_balance`); `task::scan_for_new_addresses::init` (each entry of
`new_addresses`). When the request's `coin` is the **platform ticker**:

1. *Tickers.* The map of every address whose balance is queried holds the
   platform ticker and **every ERC-20 token activated on that platform at
   call time**, a token with a zero balance included. The set does not depend
   on the activation route (`enable_eth_with_tokens`, `enable_erc20` or
   `task::enable_erc20::init`); a token removed by `disable_coin` no longer
   appears. It is the same set the HD activation report of
   [Chapter 35](35-evm-v2-activation-rpcs.md) R35.1.3(b) carries, and the
   page and account totals sum each ticker over the listed addresses. If the
   balance query of the platform or of any one token fails, the request
   fails as a whole; no partial map is returned.
2. *Scan entries that were not queried.* Besides each newly found used
   address, the scan lists the unused addresses that lie between the end of
   the previously known range and that used address. Those intervening
   entries carry an **empty** map (`{}`), not a zero entry per ticker. A
   used address carries the full map of item 1.
3. *When the scan counts an address as used.* An address is used when its
   outgoing-transaction count (nonce) is non-zero, its platform balance is
   non-zero, or the balance of any activated token at it is non-zero. An
   address that has only ever received an ERC-20 token is therefore found.

When the request's `coin` is an **activated ERC-20 token ticker** on the
same HD platform, the same methods answer from the platform's HD wallet: the
token has no HD wallet of its own and shares the platform's accounts and
known-address counts, so an address generated or found through the token
ticker is afterwards known to the platform as well and is listed by the
platform's `account_balance`. Each map then holds **that token's ticker
only**, as in the token activation report of chapter 35 R35.3A.5, and the
scan counts an address as used when its nonce or that token's balance is
non-zero.

R49.33. *Address form (reference contract).* In every answer of R49.32 the
`address` member is the full 20-byte address written as `0x` followed by 40
hexadecimal digits in the EIP-55 mixed-case checksum form: never all lower
case, never abbreviated. The reference writes the addresses of the HD
activation report (chapter 35 R35.1.3(b)) and the `from` and `to` members of
an EVM withdraw result (R49.25) in the same form. Software HD and `Trezor` do not differ in
the balance maps or in the address form; under `Trezor`,
`task::get_new_address::init` additionally has the device confirm the new
address (chapter 05 R54).

R49.34. *`from` on an ERC-20 withdraw under HD (reference contract).* For an
ERC-20 token on an HD-activated EVM platform, the reference treats `from`
exactly as for the platform coin: native-coin and token withdraws share one
sender-resolution step, on the direct `withdraw` method and on
`task::withdraw::init` alike.

1. *Accepted, against the platform's wallet.* Both selector forms of R49.2
   are accepted. The selector is resolved against the **platform's** HD
   wallet: its accounts, its known-address counts, and the coin type of the
   platform's `derivation_path`. A derivation-path selector must carry that
   coin type; the token's own coins-file entry plays no part.
2. *What the sender is used for.* The resolved address is the sender for the
   balance check (the token's balance at that address), for gas estimation
   and the nonce, and it is the completed transaction's `from` (R49.33's
   form). The fee is paid in the platform coin from the same address. Under
   software HD the key derived at the selected path signs (R49.5). Under
   `Trezor` on the task route the device signs at the selected path (R49.8,
   T49.9). Under `Trezor` on the direct route the withdraw is refused with
   `UnsupportedError` (R49.27a). That refusal comes at the signing step, so
   on this route the selector errors of item 3, and the request's other
   errors raised before signing, are answered first.
3. *A selector that does not resolve.* As in R49.27b item 3, the token
   being no exception: a derivation path that is not a standard five-level
   address path, or that carries another coin type, answers
   `UnexpectedFromAddress`. An account the platform's wallet does not hold
   answers `UnknownAccount` with `account_id`. An address whose index is at
   or above its chain's known-address count answers `UnexpectedFromAddress`.
   Such an address is one that was not created at activation, not generated
   by `get_new_address`, and not found by a scan. Each refusal is HTTP 400
   on the direct method and sits in `details` of an `Error` status on the
   task route. It is raised before any balance or nonce query and before any
   device exchange. Nothing is recorded, so the address is still unknown
   afterwards (chapter 05 R35a item 4).
4. *`from` absent.* The sender is the platform's enabled address (the
   address at `path_to_address`), with its key or its device path, for the
   token as for the platform (R49.5, R49.7). Unlike the UTXO family
   (R49.4's reference note), the EVM family does not answer
   `FromAddressNotFound` when an HD withdraw omits `from`.

> **Reloaded status (this repository, 2026-11-19; not corpus-sourced).**
> (a) For a platform ticker, the answers of R49.32 carry the platform ticker
> only: no activated token appears. The scan counts an address as used by
> its nonce and platform balance only, so an address that holds only a token
> is not found. The intervening unused entries of a scan carry a zero entry
> for the platform ticker where the reference has `{}`. The address form
> already matches R49.33 in all three answers. (b) An ERC-20 token activated
> on an HD platform is built on a single-address derivation fixed at the
> platform's enabled address. The methods of R49.32 therefore answer a token
> ticker with the error for a coin not activated with an HD wallet, and a
> `from` on its withdraw is refused with `UnexpectedFromAddress` on both
> routes and under both policies. That contradicts R49.5 and T49.9 as well as
> R49.34. Closing the gap means resolving a token's HD surfaces against its
> platform's HD wallet (R49.32's last paragraph, R49.34 item 1).

*Status note (2026-11-20), ERC-20 `from` under HD (as built).* Item (b) of
the Reloaded status above is closed for its `from` half and for the token
ticker of the HD address methods. A token activated through the public
routines on a software-HD platform now accepts `from` on `withdraw` and
`task::withdraw::init`: the selector is resolved against the platform's HD
wallet (R49.34 items 1 and 3, refused before any balance or nonce query), the
token's balance, the nonce and the signing key are those of the selected
address, and `from` of the result is that address (R49.5, R49.34 item 2). A
token on a single-key platform keeps the refusal of R49.3. Under the Trezor
policy, the task route resolves the selector in the platform's wallet and signs
at the selected path (T49.9); the direct route answers the selector errors
first and then `UnsupportedError` (R49.34 item 2). T49.9's emulator test now
builds the token through the platform coin's token builder, so it carries the
single-address derivation of an activated token. The software route is covered
by `evm_hd_p1_a_token_withdraw_with_from_is_sent_from_the_selected_address_on_both_routes`,
`evm_hd_p1_a_token_withdraw_without_from_is_sent_from_the_activated_address`,
`evm_hd_p1_a_token_selector_that_does_not_resolve_is_refused_before_any_query`
and `evm_hd_p1_a_token_on_a_single_key_platform_refuses_from_with_the_existing_text`
(T49.32). `get_new_address` on an EVM coin used to write the address in an
abbreviated form; it now writes the full EIP-55 string (R49.33), like the other
answers. `get_new_address`, `account_balance`, `task::account_balance::init`
and `task::scan_for_new_addresses::init` asked for a token ticker are served
from the platform's wallet with that token's balance only, and the scan counts
an address as used by its nonce or that token's balance (R49.32, last
paragraph). Still open from item (a): the platform ticker's maps carry the
platform ticker only, its scan rule is unchanged, and the intervening unused
entries of a scan carry a zero entry.

*Status note (2026-11-21), balance maps of a platform ticker (as built).* The
open half of item (a) of the Reloaded status above is closed for the methods
that exist in this repository; `task::get_new_address::init`, which R49.32 also
names, is not present here, so that task form stays open. For an EVM
platform ticker, `get_new_address`, `account_balance`,
`task::account_balance::init` and `task::scan_for_new_addresses::init` now
answer, at every address whose balance is queried, the platform ticker and
every ERC-20 token registered on the platform at call time, zero balances
included (R49.32 item 1); a token removed by `disable_coin` is no longer
registered and no longer appears. The totals of `task::account_balance::init`
sum each ticker over the listed addresses. If the balance query of the platform
or of any one token fails, the request fails with no partial map.
`get_new_address` stores the new address (the known count rises by one) before
any balance is asked, so when a balance query fails the request fails and the
address stays known; that was already so for a failing platform balance, and it
is now more likely because each token's balance is asked as well. In the scan
answer, the unused addresses between the end of the known range and a newly
found used address carry an empty map (item 2), and an
address is used when its nonce is non-zero, its platform balance is non-zero,
or the balance of a token registered when the scan starts is non-zero (item 3).
The activation of the platform is unchanged: its report is built as before
(R35.1.3(b)), each token's balance is asked once per address, and its scan
keeps the nonce and platform-balance rule, so an address that holds only a
token is not found by the activation-time scan. An ERC-20 ticker keeps the
token-only answers of the note above and asks no other token's balance. A TRON
platform and a TRC20 ticker keep their answers. The `page_balance` of
`account_balance` is a single `{spendable, unspendable}` balance in this
repository's answer and stays the sum of the platform ticker over the listed
addresses; R49.32 item 1 says the page total sums each ticker, which a single
balance cannot carry (open: the shape of `page_balance` for a page with
several tickers is not yet settled). The tests are the
`evm_hd_p2_*` tests of `mm2src/coins_activation/src/evm_hd_p2_tests.rs` and, for
the Trezor policy, `emulator_trezor_account_balance_of_a_platform_ticker_lists_the_platform_and_its_tokens`
(T49.31).

*Status note (2026-11-22), three open points of the platform-ticker maps
(Spec Reader round 0.5.0-21; passed the KDF Dirty Gate with §49.2.2).* The
reference answers to three points this subsection left open are recorded in
§49.2.2 below: the shape of `page_balance` and `total_balance` (R49.35), the
used-address rule and the listed entries of the scan that runs at
activation (R49.36), and what remains recorded when the balance query of a
newly generated address fails (R49.37). No sentence above was changed.

*Status note (2026-11-22), the task form of `get_new_address` and Sia under
HD (Spec Reader round 0.5.0-26; passed the KDF Dirty Gate with §49.2.3).*
R49.32 and R49.33 name `task::get_new_address::init` without its wire form,
and R49.37 item 4 gives only its precondition and order. The request, the
status values with the device-confirmation state, cancel, the error set and
the show-on-display rule of the reference are recorded in §49.2.3 below
(R49.38 -- R49.42). The same subsection records that the reference serves
no HD account method for a Sia coin (R49.43). No sentence above was
changed.

> **Code-quality finding (informative; this repository).** The Trezor
> emulator test that stands for T49.9 builds the ERC-20 coin directly with
> an HD derivation instead of activating it on a Trezor platform. It
> therefore passes although a token obtained through the public activation
> RPCs refuses `from` (the status note above, item (b)). The implementation
> status note after R49.9 reads as if T49.9 held end to end. Proposed fix:
> drive T49.9, and the software-HD half of T49.7 for a token, through the
> public token activation, so that the test fails until item (b) is closed.

T49.31. *(Reloaded-original; R49.32, R49.33.)* Against a mocked EVM node,
under a software global-HD login, activate a platform with two ERC-20
tokens, one of them holding a balance only at address `2` of account `0`
(nonce `0`, platform balance `0`). Then:
- `get_new_address` for the platform answers a `balance` map with exactly
  the platform ticker and both token tickers, and an `address` that is the
  EIP-55 form of the derived address.
- `account_balance` lists the same three tickers for every address, and
  `page_balance` sums each of them.
- `task::scan_for_new_addresses::init` from a known count of `1` finds
  address `2`, lists address `1` with an empty map, and lists address `2`
  with all three tickers.
- After `disable_coin` of one token, `account_balance` lists two tickers
  per address.
- `get_new_address` with a token ticker answers a map with that token only,
  and the platform's `account_balance` afterwards counts the new address.
Repeat the first two assertions under the `Trezor` policy on the task
routes; the maps and address forms are the same.

T49.32. *(Reloaded-original; R49.34.)* Under a software global-HD login,
with three known external addresses in account `0` of an EVM platform and
one activated ERC-20 token:
- A direct `withdraw` and a `task::withdraw::init` of the token, each with
  `from` naming address `1` (address-id form, then derivation-path form),
  build a `transfer` from address `1`. The nonce, the balance check and the
  transaction's `from` all belong to address `1`, and the key of address
  `1` signs.
- `from` naming `address_id: 3` answers `UnexpectedFromAddress`, and
  `account_id: 1` answers `UnknownAccount`. A derivation path with another
  coin type answers `UnexpectedFromAddress`. Each of these is HTTP 400 on
  the direct method and in `details.error_type` on the task route, no node
  is queried for balance or nonce, and `account_balance` afterwards still
  lists three addresses.
- Without `from`, both routes send from the enabled address.

### 49.2.2 EVM HD: balance totals, the scan at activation, and a new address whose balance query fails (reference behavior)

> **Provenance status: passed the KDF Dirty Gate on 2026-11-22, measure 0.03**
> (chapter 01 R40; attestation in the Provenance Footer).
> This subsection was written by the dirty-side specification author on
> 2026-11-22 (Spec Reader round 0.5.0-21) under the two-team procedure of
> chapter 01 §1.4A, from the rows `v2.6.0-beta`, `v3.0.0-beta` and
> `main (as of 2026-10-07)` of chapter 02 §2.15A, and from this
> repository's own tree. The source tree of the third row equals that of
> `v3.0.0-beta`. Every reference statement below holds **identically at all
> three rows** unless it names a row. It edits no sentence of R49.32 --
> R49.34, which it completes.

R49.35. *The page and account totals are per-ticker maps (reference
contract).* On an HD-activated EVM platform the totals have the same JSON
type as the `balance` of one address: an object keyed by ticker whose
values are BalanceInfo `{spendable, unspendable}` (chapter 35 R35.1.3).
Neither is ever a bare `{spendable, unspendable}` object.

1. *`account_balance`.* The result carries `account_index` (integer),
   `derivation_path` (string), `addresses` (array of `{address,
   derivation_path, chain, balance}`), `page_balance`, `limit`, `skipped`,
   `total`, `total_pages` and `paging_options`. `page_balance` is the map
   described above. For the platform ticker it holds one key per ticker of
   R49.32 item 1, each the sum over the addresses **of the returned page**,
   not of the whole account. For a token ticker it holds that token's key
   alone. A ticker whose sum is zero is still present with zero values. A
   page that lists no address (a page past the known range) answers
   `addresses: []` and `page_balance: {}`.
2. *`task::account_balance::init`.* The completed result is
   `{account_index, derivation_path, total_balance, addresses}`.
   `total_balance` is the same map, summed over every known address of the
   account's external chain. An account with no known address answers
   `total_balance: {}`.
3. *Activation report.* The `total_balance` of each account in the HD
   report of chapter 35 R35.1.3(b) is formed the same way from the entries
   that report lists. An entry whose map is empty (R49.36 item 4) adds
   nothing, so a ticker is present in a total exactly when at least one
   listed address carries it.
4. *Not specific to EVM.* The map type belongs to the answer shared by the
   HD families: the reference's UTXO and QTUM coins answer `page_balance`
   and `total_balance` as a map with their own ticker as the only key.

R49.36. *The address scan at activation (reference contract).* This rule
covers `enable_eth_with_tokens` and `task::enable_eth::init` for a platform
whose result has the HD shape. Both run the same scan.

1. *When it runs.* With `scan_policy: do_not_scan` no account is scanned.
   With `scan_if_new_wallet` (the default) the scan runs only when the
   wallet's storage holds no account at the account index that
   `path_to_address` names; that account is then created and scanned. With
   `scan` it runs in that case too, and otherwise over every stored account
   at each activation.
2. *Tokens that take part.* The ERC-20 tokens named in the same request
   (`erc20_tokens_requests`) are registered with the platform before the
   report is built. They therefore take part in the used-address test and
   appear in every queried map of the report.
3. *Used-address rule.* The rule is R49.32 item 3 unchanged: a non-zero
   nonce, a non-zero platform balance, or a non-zero balance of any of
   those tokens. An address that holds only a token balance **is** counted
   as used and is found by the activation scan.
4. *What the report lists, per account, in this order.* First every
   already known address, each with the full map of R49.32 item 1. Then
   the scan's entries by rising index: each unused address that lies
   between the previously known range and a used address is listed with an
   **empty** map (`{}`), and each used address with the full map. Unused
   addresses after the last used one are not listed and do not become
   known. Last, the addresses generated to reach the required minimum
   count, which is the larger of `min_addresses_number` and, for the
   account `path_to_address` names, that path's address index plus one.
   Those generated addresses are queried, so each carries the full map
   with zero values, not `{}`.
5. *Reach.* A used address is found when at most `gap_limit` unused
   addresses in a row precede it; the scan ends at the first longer run.
6. *What is recorded.* When the scan completes, the account's known count
   becomes the index of the last used address plus one. The intervening
   entries of item 4 are known from then on. A later `account_balance`
   queries them like any other address and shows the full map with zero
   values. The empty map appears only in the answer of the call that ran
   the scan.
7. *A failed query.* If any node query of the scan or of the report fails,
   the activation fails as a whole with `Transport` (chapter 35 R35.1.6,
   the balance-read row of its table). The known count is written only when a scan completes,
   so an interrupted scan records no address. An address generated for
   the minimum count is recorded when it is generated, before its query.
   A newly created account is stored before its scan starts. After a
   first activation that failed during the scan, the storage therefore
   holds that account with no known address, and a following activation
   under `scan_if_new_wallet` no longer scans it; `scan`, or
   `task::scan_for_new_addresses::init`, then finds its used addresses.

R49.37. *A new address whose balance query fails (reference contract).*

1. *Order of the steps in `get_new_address`.* The account is resolved
   first (`UnknownAccount`). Then the gap check runs, which may ask the
   node whether known addresses are used; a failure there ends the request
   before any address exists. Then the next address is derived and the
   raised known count is written to the wallet's storage and to the loaded
   wallet. Only after that is the address's balance queried: the platform
   coin and every activated token (R49.32 item 1).
2. *No rollback.* If that balance query fails, for the platform coin or
   for any one token, the request fails and returns no partial map, and
   **the raised count stays**. The reference has no step that withdraws
   the address. The address is known from then on: `account_balance` lists
   it, a withdraw accepts it as `from` (R49.34 item 3), and it is still
   known after a restart. The failed answer does not name the address. A
   repeated call derives the address after it.
3. *What the caller sees.* The error of `get_new_address` with
   `error_type` `Transport` and a string in `error_data`, HTTP 500, when
   the node was unreachable, the connection failed, the answer could not
   be decoded, or the node answered with a JSON-RPC error. Any other
   failure of the query answers `Internal`, HTTP 500. The method's error
   set also has `RpcInvalidResponse` (HTTP 500); no EVM node failure was
   seen to produce it. One boundary differs between the rows: a request
   that timed out inside the daemon answers `Internal` at `v2.6.0-beta`
   and `Transport` at `v3.0.0-beta`. Which node conditions the daemon
   classes as such a timeout was not established in this round.
4. *Task form.* `task::get_new_address::init` first requires a hardware
   context. Without one the task ends in an `Error` status whose `details`
   carry `HwContextNotInitialized`, before any address is derived, and the
   known count is unchanged. With one, the device is asked to confirm the
   derived address before anything is recorded; a refusal or a device
   failure records nothing. After the confirmation the count is raised and
   the balance is queried, and a failure of that query behaves as items 2
   and 3 describe, the error sitting in `details` of the `Error` status.
   The task therefore completes only where a hardware context exists,
   which qualifies R49.32's opening sentence for this one method. Chapter
   05 R54 binds this repository to choose by the coin's key policy
   instead.

> **Code-quality finding (informative; trigger: apparent with little extra
> effort while reading the order of R49.37 item 1).** A balance query that
> fails after the count was raised leaves a known address the caller was
> never told about. Each retry adds one more, and the run of unused
> addresses this builds up can later make the gap check refuse further
> addresses (`EmptyAddressesLimitReached`). Proposed change for this
> repository: either query the balance of the derived address before the
> count is recorded, or keep the count and answer the address with the
> error so the caller can use it. Either choice departs from the reference
> and would be a recorded divergence.

> **Code-quality finding (informative; trigger: apparent with little extra
> effort while reading R49.36 items 1 and 7 side by side).** Under the
> default `scan_policy`, a first activation that fails while scanning
> leaves a stored account that later activations treat as an existing
> wallet and do not scan. Used addresses beyond the minimum count then
> stay unlisted until the caller asks for a scan explicitly. Proposed
> change for this repository: treat a stored account that has no known
> address as new for the purpose of `scan_if_new_wallet`, or mark an
> account as scanned only once a scan has completed.

> **Reloaded status (this repository, 2026-11-22; not corpus-sourced).**
> (a) `account_balance` answers `page_balance` as a single
> `{spendable, unspendable}` of the requested ticker where R49.35 item 1
> has a map; the member belongs to the shared answer, so this holds for
> every HD family. `task::account_balance::init` answers `total_balance`
> as a map that always holds the requested coin's ticker, also for an
> account without addresses (chapter 38 R38.8.5), where R49.35 item 2 has
> `{}`. (b) For the scan, the open points of the status note of 2026-11-20
> in §49.2.1 stand: by R49.36 items 3 and 4 the reference counts a
> token-only address as used at activation and lists the intervening
> entries with `{}`. (c) `get_new_address` records the raised count and
> then queries the balance, with no rollback, as R49.37 item 2 describes.
> This repository has no `task::get_new_address::init` (chapter 21, the
> Reloaded note after R21.10B.4).

*Status note (2026-11-22), per-ticker totals, the scan at activation and the
rescan (as built; clean side, not corpus-sourced).* The points the Reloaded
status above lists as open are built, with two recorded divergences that the
maintainer decided on 2026-11-22.

- *R49.35, the totals.* `page_balance` of `account_balance` is a ticker-keyed
  map for every HD family (`HDAccountBalanceResponse.page_balance` is a
  `CoinBalanceMap`). Each ticker the page's entries carry is summed over the
  returned page, and a ticker whose sum is zero stays present. A UTXO, QTUM or
  Sia coin answers its own ticker. An EVM platform ticker answers the platform
  and every ERC-20 token registered on it at call time (R49.32 item 1); a TRX
  ticker answers TRX and its enabled TRC20 tokens; an ERC-20 or TRC20 ticker
  answers that token alone. `total_balance` of `task::account_balance::init`
  sums every ticker over the addresses it reports: the external chain on an EVM
  coin, which has no other, and both chains on a UTXO coin, whose answer lists
  both. The `total_balance` of an activation report is formed the same way over
  the entries the report lists; an entry with an empty map adds nothing.
  *Divergence:* where R49.35 answers `{}` -- a page that lists no address, and
  the `total_balance` of an account with no known address -- this repository
  answers a one-entry map with the requested coin's ticker and a zero balance,
  which keeps chapter 38 R38.8.5. A caller reads a ticker's balance from
  `page_balance["<TICKER>"]`, and the change is breaking for the members
  `spendable` and `unspendable` that used to sit directly under `page_balance`.
- *R49.36, the scan at activation.* `enable_eth_with_tokens` and
  `task::enable_eth::init` of an EVM (non-TRON) platform scan with the
  used-address rule of R49.32 item 3, over the tokens named in the same request:
  they are on the platform's token record before the report is built, and the
  scanner (`produce_hd_activation_scanner`) is made from that record. An address
  that holds only a token is found. The report lists, per account, the known
  addresses with the full map, the scan's entries (an unused address that lies
  between the known range and a used one with `{}`, a used address with the full
  map), and the addresses generated for the minimum count with the full map at
  zero values. Each token's `balanceOf` is asked once per address the report
  queries: the scan keeps the token balances it read while testing an address,
  and the report takes them from there. A failing node query of the scan or the
  report fails the activation with `Transport`; the known count is written only
  when a scan completes. A TRON platform keeps its answers (chapter 21).
  `add_erc20_balances_to_hd_report`, which asked each token again for every
  entry of the report, is retired.
- *Rescan, a recorded divergence.* The second code-quality finding above is
  adopted: under `scan_if_new_wallet` a stored account that has no known address
  on any of its chains is scanned at activation as a new one would be (chapter
  05, status note of 2026-11-22 after R35a). The decision is made in the shared
  `enable_hd_wallet` and reaches UTXO coins, QTUM, Sia and the EVM coins
  including TRON. An account that knows an address is left alone, and
  `do_not_scan` never scans. The rule does not tell such an account apart from
  one that knows no address because it was never used, for example one made by
  `task::create_new_account` and activated with `min_addresses_number` 0: that
  account is scanned again at every activation under the default policy, up to
  `gap_limit` addresses per chain, and on an EVM platform every token's balance
  is asked at each of them.
- *R49.37, kept as parity.* `get_new_address` keeps the order of this
  repository: the count is raised and stored before the balance query, and a
  failing query fails the request with the address still known. The first
  code-quality finding is not adopted. By the mapping of this repository, a node
  that is unreachable, a failed connection, a transport error and a JSON-RPC
  error of the platform or of a token answer `Transport` (HTTP 500). Two
  differences from item 3 remain unchanged: a `balanceOf` answer whose data
  cannot be decoded answers `Internal`, and one that is not an unsigned integer
  answers `RpcInvalidResponse`, where item 3 names `Transport` for an answer
  that could not be decoded; and this repository's `get_new_address` runs no gap
  check before it derives the address (item 1), so it has no
  `EmptyAddressesLimitReached`.

Tests: T49.33 to T49.35 are the `evm_hd_p3_*` tests of
`mm2src/coins_activation/src/evm_hd_p3_tests.rs`, with the shared scripted node
of `evm_hd_p2_tests.rs`; the UTXO case of the page total is
`test_account_balance_rpc` (`coins/src/utxo/utxo_tests.rs`), and the QTUM and
Sia answers are built by the same shared routine.

T49.33. *(Reloaded-original; R49.35.)* Against a mocked EVM node, under a
software global-HD login, activate a platform with one ERC-20 token and
three known addresses in account `0`, each holding both assets. Then:
- `account_balance` with `limit: 2` answers a `page_balance` object with
  exactly the two ticker keys, each the sum over the two listed addresses;
  the second page sums the third address alone.
- A page past the known range answers `addresses: []` and
  `page_balance: {}`.
- `task::account_balance::init` answers `total_balance` with the two
  ticker keys summed over all three addresses.
- Asked for the token ticker, both methods answer a total with the token's
  key alone.

T49.34. *(Reloaded-original; R49.36.)* Against a mocked EVM node, under a
software global-HD login with empty wallet storage, activate a platform
with one ERC-20 token where only address `2` of account `0` is used: nonce
`0`, platform balance `0`, a non-zero token balance. With the default
`scan_policy`:
- The report lists addresses `0`, `1` and `2`. Address `2` carries both
  tickers. Addresses `0` and `1`, which the scan passed over as unused,
  carry `{}`.
- `total_balance` carries both tickers.
- `account_balance` afterwards counts three addresses and shows both
  tickers, with zero values, for the unused ones.
- With `do_not_scan` on fresh storage the report lists address `0` only.
- When a token balance query fails during the scan, the activation answers
  `Transport` and no address was recorded by it.
Repeat the first assertion through `task::enable_eth::init`.

T49.35. *(Reloaded-original; R49.37.)* Against a mocked EVM node, under a
software global-HD login with one known address in account `0` and one
activated ERC-20 token, make the token's balance query fail for the next
address. `get_new_address` answers HTTP 500 with `error_type` `Transport`
and no `new_address`. Afterwards `account_balance` reports `total: 2`, and
a second `get_new_address`, with the node healthy again, answers the
address at index `2`. The same holds when the platform balance query is
the one that fails. If this repository adopts one of the changes of the
code-quality finding above, this test is rewritten to that decision and
the divergence is recorded here.

### 49.2.3 The task form of `get_new_address`, and Sia under an HD login (reference behavior)

> **Provenance status: passed the KDF Dirty Gate on 2026-11-22, measure 0.03**
> (chapter 01 R40; attestation in the Provenance Footer).
> This subsection was written by the dirty-side specification author on
> 2026-11-22 (Spec Reader round 0.5.0-26) under the two-team procedure of
> chapter 01 §1.4A, from the rows `v2.6.0-beta` and `v3.0.0-beta` of
> chapter 02 §2.15A, and from this repository's own tree. The row
> `main (as of 2026-10-07)` differs from `v3.0.0-beta` only in its read-me
> file. Every reference statement below holds **identically at both
> release rows** unless it names a row; the TRON statements hold at
> `v3.0.0-beta` only, because the earlier row has no TRON HD wallet
> (chapter 21). It edits no sentence of R49.32 -- R49.37, and it completes
> R49.37 item 4.

R49.38. *`task::get_new_address::init` (reference contract).*

1. *Request.* `coin` (string, required); `account_id` (unsigned integer,
   required, no default); `chain` (optional, `External` or `Internal`,
   default `External`); `gap_limit` (optional unsigned integer, default the
   wallet's gap limit); and the `client_id` every task init accepts
   (optional unsigned integer, default `0`). The members are those of the
   direct `get_new_address`, plus `client_id`.
2. *Result.* `{task_id}` (integer).
3. *Errors init itself answers.* Only two: `NoSuchCoin` with `{coin}`
   (HTTP 400) when the ticker is not activated, and `Internal` (HTTP 500).
   A request that cannot be decoded, for example one without `account_id`,
   is refused by the dispatcher as for any method. Init checks neither the
   coin family, nor the HD mode, nor the account, nor the hardware
   context: every such condition appears in the task status (R49.41).
4. *Families served.* A standard UTXO coin, a QTUM coin, and an EVM coin
   (platform or ERC-20 token; at `v3.0.0-beta` also a TRX or TRC20
   ticker). For every other coin kind -- BCH, SLP, QRC20, the shielded
   coins, Tendermint, Lightning and Sia among them -- init still answers a
   task id, and the task ends at once with
   `CoinIsActivatedNotWithHDWallet`, whatever the hardware context.
5. *The policy does not select the path.* The task has one path, the
   device path. It does not look at the coin's key policy. For a served
   family its first step is the hardware-context check of R49.37 item 4,
   so under a software HD login without a hardware context every served
   coin ends with `HwContextNotInitialized`, also a coin that is not in HD
   mode at all. Where a hardware context exists beside a software login
   (chapter 05 §5.10B), the task runs the device path for a software-keyed
   coin as well: the device is asked for the address at the same
   derivation path and its answer is compared with the address derived
   from the software seed (R49.39 item 3). The task then completes only
   if the device holds the same seed and passphrase. A TRX or TRC20 ticker
   cannot complete on any login: the device is asked for an Ethereum
   address, and the expected address is base58check, so the two never
   agree. That qualifies the "HD methods" item of chapter 21 R21.10B.4
   for this one method. This reading was not run against a device.

R49.39. *`task::get_new_address::status` (reference contract).* The
request and the envelope are those of R49.11 -- R49.16 and R49.20.

1. *In-progress values* (`status: "InProgress"`). Six values are declared:
   `Preparing`, `RequestingAccountBalance`, `Finishing`,
   `WaitingForTrezorToConnect`, `FollowHwDeviceInstructions`, each a bare
   JSON string in `details`, and `ConfirmAddress`, an object (item 2). The
   task sets three of them, in this order: `Preparing` from the start and
   through the checks of R49.41 item 1; `ConfirmAddress` once the device
   asks for a button press; `RequestingAccountBalance` once the address
   exchange with the device has ended, whether it succeeded or failed. No
   path of this task was seen to set `Finishing`,
   `WaitingForTrezorToConnect` or `FollowHwDeviceInstructions`: the task
   does not reconnect a device, and the confirmation state stands where
   the generic device-instruction value would.
2. *The device-confirmation state.* `details` is
   `{"ConfirmAddress": {"expected_address": "<address>"}}`. The string is
   the address the daemon derived, written exactly as the `address` member
   of the final result: the coin's own display form for a UTXO or QTUM
   coin (legacy, CashAddress or SegWit, as the coin is configured) and the
   EIP-55 form of R49.33 for an EVM coin. The caller shows it so the user
   can compare it with the device's screen.
3. *The daemon compares as well.* When the device has answered, the
   daemon compares the address string the device returned with
   `expected_address`. If they differ, the task ends with `Internal` and
   records nothing, even though the user pressed the button.
4. *Awaiting values* (`status: "UserActionRequired"`). `details` is the
   string `EnterTrezorPin` or `EnterTrezorPassphrase`. The answer goes
   through `task::get_new_address::user_action` with `task_id` and a
   `user_action` of R49.22's form:
   `{"action_type": "TrezorPin", "pin": "<pin>"}` or
   `{"action_type": "TrezorPassphrase", "passphrase": "<passphrase>"}`.
   After an accepted action the status returns to the in-progress value
   that preceded the wait. An action of the other type is accepted by the
   `user_action` call, and the task then ends with `UnexpectedUserAction`
   carrying `{expected}`. A wait that is not answered within 300 seconds
   ends the task with `Timeout`. A `user_action` for a task that is not
   waiting answers `Internal` (HTTP 500), and one for an unknown task
   `NoSuchTask` (HTTP 400).
5. *The `Ok` result.* `details` is the result of the direct method with
   no wrapper: `{"new_address": {address, derivation_path, chain,
   balance}}`. `balance` is a map from ticker to
   `{spendable, unspendable}` for every served family: the coin's own
   ticker alone for a UTXO or QTUM coin, the tickers of R49.32 for an EVM
   coin.
6. *One step the direct method does not have.* For a UTXO or QTUM coin on
   Electrum servers, after the balance was read the task registers the new
   address with the coin's address subscription, so that later balance
   events cover it. A failure of that step ends the task with
   `FailedScripthashSubscription`; the address is already recorded then.

R49.40. *`task::get_new_address::cancel`, and what stays recorded
(reference contract).* The request is `{task_id}`.

1. *When it is allowed.* At any moment before the task has reached `Ok`
   or `Error`, including while a PIN or passphrase is awaited and while
   the device shows the address. The call answers success, the task is
   stopped, and a later status call answers `NoSuchTask` (R49.14). A
   finished task answers `TaskFinished` (HTTP 409), an unknown one
   `NoSuchTask` (HTTP 404). This task has no clean-up step of its own on
   cancel.
2. *Before the device has confirmed.* Nothing is recorded: the known
   address count and the wallet's storage are unchanged, and the next
   request derives the same address again. The same holds for a refusal
   on the device, a device failure, a mismatch (R49.39 item 3) and every
   earlier error. Whether the device's screen is cleared when the task is
   cancelled was not established.
3. *After the device has confirmed.* The raised count is written to the
   wallet's storage and to the loaded wallet immediately after the
   confirmation, before the balance is asked (R49.37 item 4). A cancel
   that arrives during the balance query, and a failure of that query or
   of the step of R49.39 item 6, leave the address known, with no
   rollback, exactly as R49.37 item 2 describes. The caller was shown the
   address in `expected_address`, which is the one thing that differs
   from the direct method's failed answer.
4. *What "recorded" is.* Only the count of known addresses of the
   account's chain. The reference stores no address string per address;
   every listing derives the addresses again from the count.

R49.41. *The `Error` status (reference contract).* `details` carries
`error_type` and, where given, `error_data` (R49.20). The status call
itself is successful, so the HTTP classes of these errors are not seen by
the caller of the task.

1. *Order of the checks.* The first failing one wins: the coin family
   (`CoinIsActivatedNotWithHDWallet`); the hardware context
   (`HwContextNotInitialized`); the coin's HD mode
   (`CoinIsActivatedNotWithHDWallet`); the account (`UnknownAccount`);
   the gap check of R49.37 item 1, made with the request's `gap_limit`;
   the address limit; the coin's device coin name (item 3); the device;
   the recording; the balance; the subscription of R49.39 item 6.
2. *The set* (`error_type`, `error_data`):
   `HwContextNotInitialized` (none); `NoSuchCoin` (`{coin}`);
   `UnexpectedUserAction` (`{expected}`);
   `CoinIsActivatedNotWithHDWallet` (none); `UnknownAccount`
   (`{account_id}`); `InvalidBip44Chain` (`{chain}`);
   `ErrorDerivingAddress` (string); `AddressLimitReached`
   (`{max_addresses_number}`); `EmptyAddressesLimitReached`
   (`{gap_limit}`); `RpcInvalidResponse` (string); `WalletStorageError`
   (string); `FailedScripthashSubscription` (string); `Timeout` (the
   duration, an object `{secs, nanos}`); `HwError` (string, one word of
   the vocabulary of chapter 55 R55.2.17); `Transport` (string);
   `Internal` (string). The direct `get_new_address` shares this set. No
   served family was seen to produce `InvalidBip44Chain`: both chain
   values are accepted.
3. *Device coin name.* A coin whose configuration has no `trezor_coin`
   ends with `Internal` after the address was derived and before the
   device is asked. An ERC-20 token uses its platform's value.
4. *Refusal on the device.* The user rejecting the address on the device
   ends the task with `HwError` and `error_data` `UserCancelled`. A wrong
   PIN gives `HwError` with `InvalidPin`. The other failure answers of
   the device map to their words of the same vocabulary.
5. *Device not reachable.* A device that was unplugged, or that an
   earlier call found unreachable, gives `HwError` with
   `NoTrezorDeviceAvailable`; a transport failure without a vocabulary
   word gives `Internal`. The task does not try to connect again. Once
   the hardware context is marked unreachable, later tasks fail the same
   way until it is initialized anew (chapter 05 §5.10A).
6. *Wrong device.* The task has no identity check of the device. The
   vocabulary word `FoundUnexpectedDevice` is not produced by it. A
   device that holds another seed, or the right seed with another
   passphrase, shows its own address at the path; the user sees that it
   differs from `expected_address`. If the user confirms anyway, the
   comparison of R49.39 item 3 ends the task with `Internal`. The caller
   cannot tell this case from other internal failures by `error_type`.
7. *After the confirmation.* A failing balance query maps as R49.37 item
   3 says for an EVM coin (`Transport`, `Internal`, `RpcInvalidResponse`);
   a failing write of the count gives `WalletStorageError`.
8. *Cancel is not an error status.* A cancelled task has no status at all
   (R49.40 item 1).

R49.42. *Show-on-display (reference contract).* In the task form the
device is always asked to **show** the address and to wait for the user's
button press; there is no silent variant and no request member that
switches it off. This holds for every served family:

- *UTXO and QTUM.* The Bitcoin-family address request, with the coin's
  `trezor_coin` name, the full derivation path, and the script type that
  matches the coin's address format: pay-to-public-key-hash for the legacy
  and CashAddress formats, native SegWit for the SegWit format.
- *EVM (platform and token).* The Ethereum address request with the full
  derivation path. No chain identifier or network definition is sent, so
  the device labels the address by its own rules.
- *TRON.* The same Ethereum request, which cannot succeed (R49.38
  item 5).

The direct `get_new_address` never contacts a device, under either
policy. Under the `Trezor` policy it derives the address from the stored
account public key and records it without any confirmation.

R49.43. *Sia under an HD login (reference contract).* The reference has
no HD account set for a Sia coin at either row.

1. *Activation.* Under a software global-HD login a Sia coin activates as
   a single address at the fixed path of chapter 20 §20.4.1, and its
   activation result is the single-address form (chapter 46 R46.2.4, as
   corrected in chapter 20 §20.10 D1). Under a hardware login the
   activation is refused (chapter 46 R46.1.3).
2. *`task::get_new_address::init` and `get_new_address`.* Not served.
   The direct method answers `CoinIsActivatedNotWithHDWallet` (HTTP 400).
   The task form answers a task id and then that error in the status, by
   R49.38 item 4. No hardware context is consulted, the task shows no
   state but `Preparing`, there is no result shape, and nothing is
   recorded. The question of what stays recorded when the balance query
   fails does not arise.
3. *`account_balance` and `task::account_balance::init`.* Not served, in
   the same two ways. There is therefore no reference shape of
   `page_balance` or `total_balance` for a Sia coin. The same holds for
   `task::scan_for_new_addresses::init` and `task::create_new_account`.
4. *`scan_policy`.* The Sia activation request has no `scan_policy`,
   `min_addresses_number` or `path_to_address` member. It has `gap_limit`,
   which activation does not act on (chapter 46, request table). No
   refusal of a `scan_policy` sent anyway was seen, and it has no effect.
   No address scan runs and no used-address test exists for Sia.
5. *Consequence.* Everything this repository serves for Sia under HD --
   the HD activation report, the account methods, the scan and the
   used-address test (chapter 20 §20.10 D1, chapter 46) -- is a Reloaded
   extension with no reference contract to match. Its shapes follow the
   shared HD answers of R49.35 by this repository's own choice.

> **Code-quality finding (informative; trigger: apparent with little extra
> effort while reading R49.39 item 3 and R49.41 item 6 side by side).** A
> device that derives another address is reported as `Internal`, after the
> user has already pressed the button, and with no discriminant a client
> could act on. A device with the wrong seed or passphrase is the most
> likely cause, and it is a user-correctable condition. Proposed change
> for this repository, when it builds the task form: answer a typed
> request-class error for the mismatch (a Reloaded discriminant, since the
> reference has none), and state in the client documentation that the
> on-screen comparison by the user is the check that matters.

> **Code-quality finding (informative; trigger: apparent with little extra
> effort while reading R49.38 item 5).** The task form takes the device
> path for every coin, so it cannot serve a software-keyed coin and, with
> a hardware context beside a software login, it compares a device address
> with a software-derived one. Chapter 05 R54 already binds this
> repository to choose by the coin's key policy. Proposed shape for this
> repository: under the software policy the task derives, records and
> queries without any device state, and reports `Preparing`, then
> `RequestingAccountBalance`, then the result.

> **Reloaded status (this repository, 2026-11-22; not corpus-sourced).**
> This repository has no `task::get_new_address::init` (chapter 21, the
> Reloaded note after R21.10B.4; the Reloaded status of §49.2.2).
> R49.38 -- R49.42 are the reference contract a future task form is
> measured against, with R54 of chapter 05 deciding the software case.
> The direct `get_new_address` runs no gap check (the status note of
> 2026-11-22 in §49.2.2). `account_balance` and
> `task::account_balance::init` serve a Sia coin under HD with its own
> ticker as the single map key (the same status note), which R49.43 item 5
> classes as a Reloaded extension.

*Status note (2026-11-22), the task form of `get_new_address` (as built).*
This repository now serves `task::get_new_address::init`, `::status`,
`::user_action` and `::cancel` (the Reloaded note above no longer holds for
the task form). It binds nothing in the sentences of R49.38 -- R49.42 above;
it records what is built and where it differs from the reference.

- *What is built.* The request is that of R49.38 item 1 (`account_id`
  required, `chain` default `External`, optional `gap_limit`, `client_id`
  as every task init). Init answers only `NoSuchCoin` and `Internal`. The
  served families are the standard UTXO coins, QTUM, an EVM platform and an
  ERC-20 token, TRX and a TRC20 token, and Siacoin; every other coin kind
  ends with `CoinIsActivatedNotWithHDWallet`. The in-progress values are
  `Preparing`, `ConfirmAddress {expected_address}` and
  `RequestingAccountBalance`; the awaiting values and the user action are
  those of R49.39 item 4, an action of the other type ends the task with
  `UnexpectedUserAction {expected}` and a wait of 300 seconds with `Timeout`.
  The result is the answer of the direct method with no wrapper. The order of
  the checks is that of R49.41 item 1, without the subscription step.
  The derivation, the recording and the balance step are the code of the direct
  `get_new_address`, split into steps.
- *The path follows the coin's key policy (chapter 05 R54).* Under the
  software policy the task derives, records and queries without any device
  state and never touches the device, also when a hardware context exists
  beside the login; it shows `Preparing` and then `RequestingAccountBalance`
  and completes. Under the `Trezor` policy it looks up the hardware context at
  call time (`HwContextNotInitialized` when the slot is empty; another device
  than the coin was activated with answers `FoundUnexpectedDevice`, chapter 05
  R58a), derives the address from the stored account key, asks the device to
  **show** it (R49.42), and shows `{"ConfirmAddress": {"expected_address"}}`
  while the device waits. Nothing is recorded before the confirmation; the
  count is raised and written right after it, and the balance is queried.
  A refusal on the device ends the task with `HwError` `UserCancelled`.
- *Recorded divergences from the reference.* (1) The software case completes
  where the reference ends with `HwContextNotInitialized` (R49.38 item 5), and a
  TRX or TRC20 ticker completes on the software path, the only one it has,
  because a TRON coin cannot be activated under the `Trezor` policy. (2) Siacoin
  is served on the software path, as the direct method is (R49.43 items 2 and 5;
  a Reloaded extension). (3) An address that the device shows differently from
  `expected_address` ends the task with the typed request error
  `DeviceAddressMismatch` and `error_data` `{expected_address, device_address}`
  (HTTP 400), where the reference answers `Internal` (R49.39 item 3, the first
  code-quality finding of this subsection); nothing is recorded. The comparison
  the user makes on the device's screen is the check that matters; the daemon's
  comparison is a second line. (4) The gap check of R49.41 item 1 runs in the
  task, with the request's `gap_limit` (the wallet's by default), and answers
  `EmptyAddressesLimitReached {gap_limit}` before an address is derived (a
  `gap_limit` of `0` is not checked, this repository's choice: the text above
  says nothing about zero); the direct `get_new_address` still runs none (the
  status note of 2026-11-22 in §49.2.2). A failure of the node during the check
  ends the task before any address exists. (5) The chain `Internal` is refused
  for an EVM coin and for a TRON coin in the task form, with `InvalidBip44Chain
  {chain}`, as the direct method refuses it; the reference accepts both chains
  (R49.41 item 2). UTXO and QTUM accept both. (6) There is no
  address-subscription step and no `FailedScripthashSubscription`: this
  repository has no Electrum scripthash subscriptions for R49.39 item 6 to
  attach to. (7) No rollback, as in R49.37 item 2 and R49.40 item 3: a failure
  after the confirmation (after the recording under the software policy), and a
  cancel during the balance query, leave the address known. The task has no
  clean-up step.
- *Tests.* T49.36 is rewritten by the note below the tests of this subsection.
  Without a device: the software path for UTXO, QTUM, an EVM platform, an ERC-20
  token, a TRX and a TRC20 ticker and a Siacoin (`coins/src/utxo/utxo_tests.rs`
  `leb_*`, `coins_activation` `evm_hd_p4_tests.rs`, the TRON tests,
  `sia_activation.rs`), the gap check, the refusal of the internal chain for EVM
  and TRON, `UnknownAccount`, an unsupported family, `NoSuchCoin` from init, the
  empty hardware slot and the replaced device under the `Trezor` policy, a
  failing balance query after the recording, and the wire forms of the new
  errors (`init_get_new_address.rs`). T49.37 and the runs of T49.38 are written
  for the emulator (`trezor-emulator-tests`, `eth_trezor_emulator_tests.rs`);
  the note below the tests maps every run to its emulator test, its unit test
  with mocks, or the check that stays open.

*Status note (2027-01-02, KDF Spec Reader; maintainer decision of 2027-01-02; KDF Dirty Gate:
PASS on 2027-01-02, measure 0.04), to item (6) of the note above.* Once the maintainer decision
of 2027-01-02 is built, item (6) no longer describes this repository. This repository has
Electrum script-hash subscriptions for the balance stream (chapter 38 R38.6.5). Under the
maintainer decision of 2027-01-02, an address recorded by this task, or by any other address
RPC, joins a running balance stream (chapter 38, the status note of 2027-01-02 after R38.6.5,
item 2.2). If that step fails, the task does not end: it still reaches `Ok`, and
`FailedScripthashSubscription` is still never answered. The reference step of R49.39 item 6 is
unchanged.

T49.36. *(R49.38, R49.41.)* With a software global-HD login and no
hardware context, call `task::get_new_address::init` for an HD-activated
UTXO coin, a QTUM coin, an EVM platform and an ERC-20 token. Each answers
a task id, and each status is `Error` with `details.error_type`
`HwContextNotInitialized`. `account_balance` afterwards reports the same
`total` as before. The same call for a ticker that is not activated
answers `NoSuchCoin` from init itself. If this repository builds the
software case of R54 instead, this test is rewritten to that decision and
the divergence is recorded here.

T49.37. *(R49.39, R49.40, R49.42.)* Against a Trezor emulator, under the
`Trezor` policy, for a UTXO coin and for an EVM platform: start the task
and poll. The status passes through `InProgress` with
`{"ConfirmAddress": {"expected_address"}}`, whose string equals the
`address` of the later result. While that state is shown,
`account_balance` reports the old `total`. After the button press the
status reaches `Ok` with `{"new_address": {address, derivation_path,
chain, balance}}`, and `total` has risen by one. In a second run, cancel
while `ConfirmAddress` is shown: the cancel answers success, the status
answers `NoSuchTask`, `total` is unchanged, and the next run offers the
same `expected_address`.

T49.38. *(R49.41.)* Against a Trezor emulator: reject the address on the
device. The status is `Error` with `error_type` `HwError` and
`error_data` `UserCancelled`, and `total` is unchanged. With the emulator
loaded with another seed than the one the coin was activated on, confirm
the address: the status is `Error` with `Internal`, and `total` is
unchanged. Make the balance query fail after a confirmation: the status
is `Error` with `Transport`, and `total` has risen by one.

> *Status note (2026-11-22), T49.36 to T49.38 as built.* T49.36 is rewritten to
> the decision recorded in the status note above: with a software HD login and
> no hardware context the task for an HD-activated UTXO coin, a QTUM coin, an
> EVM platform and an ERC-20 token reaches `Ok` with `{"new_address": {address,
> derivation_path, chain, balance}}`, shows only `Preparing` and
> `RequestingAccountBalance`, and the `total` of `account_balance` rises by one;
> a ticker that is not activated still answers `NoSuchCoin` from init. The
> sentence of T49.36 above is the reference's expectation and stays.
>
> *Coverage map of T49.37 and T49.38.* E is an emulator test of
> `eth_trezor_emulator_tests.rs` (every name starts with
> `emulator_trezor_get_new_address_`), U a unit test with mocks, O a check that
> is open and has to be made by hand on a Trezor.
>
> - T49.37, `ConfirmAddress` and the press, EVM platform. E
>   `shows_the_address_and_records_it_after_the_button`: the status shows the
>   address of the later result, the count is unchanged until the press and
>   raised by one after it. U: the wire form of `ConfirmAddress`. O: the address
>   in full on the device's screen.
>
> - T49.37, the same for a UTXO coin. E
>   `utxo_shows_the_address_and_records_it_after_the_button`, with a
>   Bitcoin-style node stub that answers an empty `listunspent`; the device
>   request is right because the address the device shows is the daemon's. U:
>   `leb_r4942_the_device_request_of_a_utxo_coin` (the device name and the
>   script type). O: the screen check.
>
> - T49.37, cancel while the address is shown. E
>   `cancel_while_the_address_is_shown_records_nothing` (EVM): the cancel
>   answers success, the task is gone, the count is unchanged, the next task
>   offers the same address.
>
> - T49.38, the rejection on the device. Open, to be checked by hand on a
>   Trezor. The emulator test `refused_on_the_device_is_user_cancelled` (EVM) is
>   `#[ignore]`d: on the pinned T2T1 emulator the address screen has one button
>   (confirm) and no cancel. The debug link's "no" opens an "Address mismatch?"
>   screen with a back button and a "Quit" button, and "Quit" ends the emulator
>   process, so the host sees no `UserCancelled`. U: the mapping of the
>   device's answers (the mock cover stays). O: the refusal on the model's own
>   buttons.
>
> - T49.38, another seed. E `another_seed_is_found_unexpected_device` (EVM): the
>   emulator is loaded with another seed after the activation and the task ends
>   with `HwError` `FoundUnexpectedDevice` before the address is shown (chapter
>   05 R58a), the count unchanged; the reconnect needs `TREZOR_EMULATOR_UDP`. U:
>   the same refusal for a UTXO coin (the `leb_` replaced-device test of
>   `utxo_tests.rs`). The `Internal` of the sentence above is not what this
>   repository answers.
>
> - T49.38, the mismatch. E `another_passphrase_is_a_device_address_mismatch`
>   (EVM): with passphrase protection on, the first passphrase request (the
>   identity check) is answered with the activation's passphrase and the second
>   (the address request) with another one; the device shows the other hidden
>   wallet's address and the task ends with `DeviceAddressMismatch` naming both
>   addresses, the count unchanged. U: the wire form of the error.
>
> - T49.38, the failing balance query after the confirmation. E
>   `a_failing_balance_query_leaves_the_address_known` (EVM): the node answers
>   an error after the press, the task ends with `Transport` and the count is
>   raised by one. U: `leb_a_failing_balance_query_leaves_the_address_known` and
>   `evm_hd_p4_a_failing_balance_query_leaves_the_address_known`.

T49.39. *(R49.43; reference parity statement, not a test of this
repository.)* At the reference, with a software global-HD login and an
activated Sia coin, `get_new_address` and `account_balance` answer
`CoinIsActivatedNotWithHDWallet`, the task forms answer it in their
status, and the activation result is the single-address form with or
without a `scan_policy` member. This repository's Sia answers are tested
by its own HD tests (chapter 20 §20.10 D1).

### 49.2A Cosmos-family fee descriptors (gated text; passed the KDF Dirty Gate on 2026-11-08)

> **Provenance status: passed the KDF Dirty Gate on 2026-11-08, measure 0.03**
> (chapter 01 R40; attestation in the Provenance Footer). This subsection was
> written by the dirty-side specification author on 2026-11-08 (Spec Reader
> round 0.4.0-11) from the reference state `tendermint-priority-fee (as of
> 2025-07-24)` compared against its base `dev (as of 2025-07-18)`, with the
> released rows `v2.6.0-beta` and `v3.0.0-beta` read for the explicit form
> only (all rows of chapter 02 §2.15A), and from this repository's own tree.
> R49.28 and R49.30 describe behavior **both released designations** have;
> R49.29 describes the unmerged, never-approved draft only. The maintainer
> decided on 2026-11-08 (decision FN (a)) to include the feature; the names
> are open under chapter 36 D36.4. Rules continue this chapter's sequence
> (R49.28 onward) although they sit before §49.3.

R49.28. *Explicit Cosmos form.* For a Tendermint platform coin and a
Tendermint token, the direct `withdraw` method, `task::withdraw::init`, the
staking requests of [Chapter 18](18-tendermint-ibc-htlc.md) §18.6A
(`add_delegation`, `remove_delegation`, `claim_staking_rewards` and their
namespaced aliases, through their optional `fee` member) and a withdraw that
is routed as an IBC transfer (chapter 18 §18.4) shall accept the fee
descriptor

```json
{"type": "CosmosGas", "gas_limit": 125000, "gas_price": 0.03}
```

where `gas_limit` is an unsigned integer that becomes the signed
transaction's gas limit (chapter 18 R18.6B.3) and `gas_price` is a number in
the platform's base denom per gas unit that becomes the selected gas price
(chapter 18 R18.6B.1 item 1). The fee **amount** is still simulation-derived
(chapter 18 R18.6B.2): `gas_limit × gas_price` is **not** the amount, unlike
the EVM `EthGas` form of [Chapter 57](57-evm-fee-inputs.md) R57.7.1. A token
withdraw pays this fee in the platform denom (chapter 18 R18.11.11). Both
members are required; a descriptor missing one fails request parsing like
any malformed `fee` object (the request-parse failure of
[Chapter 55](55-coin-activation-wire-contract.md) §55.1). The tag spelling is
`CosmosGas` exactly (the same serialization rule as chapter 57 R57.7.1's
note). This form exists at both released designations.

R49.29. *Priority Cosmos form (draft row only).* The same requests shall
accept the descriptor

```json
{"type": "CosmosGasPriority", "gas_limit": 125000, "gas_price_option": "High"}
```

where `gas_limit` is as in R49.28 and `gas_price_option` is one of exactly
four case-sensitive strings — `Low`, `Average`, `High`, `Default` — naming
a level of the coin's `priority_gas_prices` ([Chapter 36](36-tendermint-v2-activation-rpcs.md)
R36.3.5): the first three select positions 0, 1 and 2 of the array;
`Default`, and every level on a coin whose `protocol_data` has no array,
selects the coin's default gas price (chapter 18 R18.6B.1 item 2). A token
withdraw selects from its platform coin's array (chapter 36 R36.3.6). Any
other `gas_price_option` string, or a missing member, fails request parsing
as in R49.28. No level is ever an error: an unhonorable level is the
default price. The tag and member spellings are those of the reference
draft, kept under chapter 36 D36.4 option (a) and to be renamed
consistently with chapter 18 §18.6B and chapter 35 R35.6.8 if (b) or (c) is
chosen.

R49.30. *A foreign fee form on a Cosmos request.* At both released
designations and at the draft row, a `fee` descriptor of a **non-Cosmos**
type that parses (`UtxoFixed`, `UtxoPerKbyte`, `EthGas`, `EthGasEip1559`,
`Qrc20Gas`) on a Tendermint withdraw, staking or IBC request is **ignored
without error**: the default gas price and the operation's default gas
limit are used as if no descriptor had been sent. Reloaded shall **not**
copy this: such a descriptor shall be refused with the structured
withdrawal error of R49.20, discriminant `InvalidFeePolicy`, HTTP 400 (the
arm R49.27a already lists for a fee descriptor of a type the coin does not
take, [Chapter 38](38-utxo-coin-maintenance-and-features.md)
R38.6.6l/R38.6.6m), on the direct method and in `details` on the task
route, and the staking requests shall answer their own structured error
with the same meaning. *(Reloaded divergence; D49.1.)*

*Reloaded status (2026-11-09):* by the maintainer's decision of 2026-11-09
(D49.1, option (b)) such a descriptor is ignored without error, for parity,
on the direct method, on the task route and on the staking requests: the
default gas price and the operation's default gas limit apply. The refusal
above records the state before that decision.

R49.31. *What the completed payload shows.* For a Tendermint withdraw the
`fee_details` member of the transaction-details object (R49.25) carries the
fee `amount` as a decimal string in the platform coin's display precision —
the integer of chapter 18 R18.6B.2 scaled by the platform's `decimals` —
the platform `coin` ticker, and the `gas_limit` the transaction was signed
with. T18.6B.1 of chapter 18 asserts the amount through this member.

> **Reloaded status (informative; this repository's tree, 2026-11-08).** The
> shared fee descriptor has neither Cosmos form (chapter 57 §57.7 finding),
> so a Tendermint withdraw, staking or IBC request carrying either fails
> **request parsing** today, and the Tendermint fee computation ignores the
> descriptor it is handed (a code comment in this repository's Tendermint
> helpers records the missing form). Adding both forms, the refusal of
> R49.30 and the level selection of chapter 18 §18.6B closes the gap. The
> `fee_details` shape of R49.31 already matches.
>
> *As built 2026-11-09 (clean-side note): implemented; the status note after R49.30 records the decided
> behavior (ignore, D49.1 option (b)); see the As-built note of §49.2A.*

**D49.1 (maintainer decision; resolved).** *Resolved: the maintainer's decision of 2026-11-09, option (b), ignore for parity (R49.30); to be reassessed after field use.* *Foreign fee form on a Cosmos
request.* R49.30 binds a refusal where every reference state silently
ignores the descriptor. Options: (a) refuse with `InvalidFeePolicy` as
written (recommended: the UTXO and EVM families already refuse, R49.27a,
and a caller who sent an EVM descriptor to a Cosmos coin has made a
mistake worth reporting); (b) ignore as the reference does, for parity.
No peer observes the outcome, so no compatibility switch is engaged
either way (`docs/COMPAT_SWITCHES.md`, default-side rule arm 1).

T49.28. *Explicit Cosmos form (R49.28, R49.31).* Against a mocked backend
whose simulate query reports a fixed `gas_used`: a Tendermint platform-coin
withdraw with the `CosmosGas` descriptor, on the direct method and on
`task::withdraw::init`, signs a transaction whose gas limit equals the
descriptor's `gas_limit` and whose `fee_details.amount` equals the chapter
18 R18.6B.2 figure for the descriptor's `gas_price`; the same descriptor
with a different `gas_limit` yields the same `amount`; a Tendermint token
withdraw with the descriptor pays the fee in the platform denom; a
descriptor missing `gas_price` or `gas_limit` fails request parsing on both
routes; `add_delegation` with the descriptor signs with the descriptor's
gas limit.

T49.29. *Priority Cosmos form (R49.29).* On a platform coin with
`priority_gas_prices` the four `gas_price_option` values select the three
configured figures and the default price respectively (amounts as in
chapter 18 T18.6B.1); on a platform coin without the array every value
selects the default price and no error is raised; on a token the platform's
array is used; `gas_price_option: "high"` (lower case) and
`gas_price_option: "Medium"` each fail request parsing on both routes.

T49.30. *Foreign form refused (R49.30; Reloaded-original).* A Tendermint
withdraw carrying `{"type": "EthGas", "gas_price": 1, "gas": 21000}` answers
HTTP 400 with `error_type: "InvalidFeePolicy"` on the direct method and
`details.error_type == "InvalidFeePolicy"` on the task route, and no
transaction is simulated or broadcast; the same with a `UtxoFixed`
descriptor; `add_delegation` with an `EthGas` descriptor answers its
structured error and broadcasts nothing.

*Reloaded status (2026-11-09):* by the maintainer's decision of 2026-11-09
(D49.1, option (b)) the test is built as: the same withdraw with an `EthGas`
descriptor succeeds on the direct method and on the task route, signed with
the coin's default gas price and the operation's default gas limit, exactly
as the same withdraw without a descriptor; the same with a `UtxoFixed`
descriptor; a delegation fee computed with an `EthGas` descriptor uses the
delegation's default gas limit. The sentence above records the state before
that decision.

> **As built (2026-11-09; R49.28 -- R49.31, T49.28 -- T49.30).** The shared fee
> descriptor has two more variants: `CosmosGas {gas_limit: u64, gas_price: f64}` and
> `CosmosGasPriority {gas_limit: u64, gas_price_option}`, with the tags spelled exactly so and the four
> case-sensitive level strings `Low`, `Average`, `High`, `Default`; a missing member or another string fails
> request parsing. The Tendermint withdraw (coin and token), the staking requests and the task route (which calls
> the same `withdraw`) read them through the fee-intent function of chapter 18 §18.6B; any other descriptor on a
> Tendermint request is ignored without error (R49.30, D49.1 option (b)). The UTXO, SLP, EVM, QRC20 and Siacoin
> withdraw paths refuse both forms through their existing wrong-fee-type arm (`InvalidFeePolicy`; the NFT
> withdraw's `InvalidRequest`); the shielded coin refuses any `fee` as before. **Not changed:** the TRON
> and Solana (SOL, SPL) withdraws never inspect `fee`. **Note:** `EthGasEip1559`, named in R49.30, is not a variant of this
> repository's descriptor, so such a request fails parsing before it reaches any coin. `gas_price` is read as a
> JSON number (`f64`), so a numeric string fails parsing.
> Test coverage: the staking requests, the task route and the swap sends are covered through the fee computation
> they share, not end to end (`docs/UNIT_TESTS.md`).

*2026-11-10 (clean-side note): a TRON withdraw now refuses any `fee` descriptor with `InvalidFeePolicy`
(ch.21 R-WP6); Solana still does not read it.*

*2026-11-20 (clean-side note): the shared fee descriptor has one more form, `Tron`, without members; other members
of the object are ignored. A TRON withdraw refuses it with `InvalidFeePolicy` like any other form (ch.21 R-WP6).
The UTXO, SLP, EVM, QRC20 and Siacoin withdraw paths refuse it through their existing wrong-fee-type arm
(`InvalidFeePolicy`; the NFT withdraw's `InvalidRequest`), and the shielded coin refuses any `fee` as before. A
Tendermint request ignores it without error, like any other foreign form (D49.1, option (b)), and Solana does not
read it. Before, a request with such a `fee` failed request parsing.*

## 49.3 Status request and retention

R49.11. `task::withdraw::status` shall accept:

- `task_id` (integer, required) -- task identifier returned by R49.10.
- `forget_if_finished` (boolean, optional, default true) -- whether a terminal
  task shall be removed after this status read.

R49.12. When `forget_if_finished` is omitted, it shall behave as `true`. If the
requested task is terminal and `forget_if_finished` is true, the status call
shall return the terminal status once and remove the task from the task
registry. A later status call for the same `task_id` shall fail as an unknown
task.

R49.13. If `forget_if_finished` is false, a terminal status read shall not remove
the task. Repeated status calls for the same `task_id` shall continue to return
the same terminal task-status object until the task is forgotten by another
terminal read with `forget_if_finished` true or by implementation-defined
registry cleanup outside the compatibility contract.

R49.14. A status call for a task that is cancelling or no longer registered
shall fail as an unknown task. Cancellation is not represented as a public
withdraw task-status variant.

T49.12. Poll an in-progress withdrawal without `forget_if_finished`. The request
shall be accepted, and omission shall be equivalent to `forget_if_finished:
true` for any later terminal read.

T49.13. Poll a successful terminal withdrawal without `forget_if_finished`. The
first call shall return the terminal success status, and the next call for the
same `task_id` shall fail as an unknown task.

T49.14. Poll a terminal withdrawal with `forget_if_finished: false` twice. Both
calls shall return the same terminal status and shall not forget the task.

T49.15. Poll a terminal withdrawal with `forget_if_finished: false`, then poll
with `forget_if_finished: true`, then poll again. The second poll shall return
the terminal status and forget the task; the third poll shall fail as an
unknown task.

## 49.4 Status response wire shape

R49.15. `task::withdraw::status` shall return the standard mmrpc 2.0 response
envelope. For any registered task status, including terminal task failure, the
RPC call itself is successful and the mmrpc response contains a top-level
`result` member. Transport, decode, authorization, or unknown-task failures are
RPC errors and are not task-status objects.

R49.16. The `result` member of a successful status-RPC call shall be a
task-status object serialized with:

- `status` -- one of `InProgress`, `UserActionRequired`, `Ok`, or `Error`.
- `details` -- the payload for that status.

R49.17. `status: "InProgress"` shall carry a withdrawal progress value in
`details`. Clients shall treat the value as a progress indicator only and shall
continue polling.

R49.18. `status: "UserActionRequired"` shall carry a hardware-wallet action
request in `details`. For the EVM Trezor task path, the request may identify a
Trezor PIN request as `EnterTrezorPin` or a Trezor passphrase request as
`EnterTrezorPassphrase`. Clients shall present or collect the requested action
and submit it through `task::withdraw::user_action` (R49.22).

R49.19. `status: "Ok"` shall carry the completed transaction-details object
directly in `details`. Clients shall not expect an additional `result` field
inside `details`.

R49.20. `status: "Error"` shall carry the serialized structured withdrawal
error directly in `details`. The error payload shall include the public
`error_type` discriminator and any bound `error_data`; compatibility metadata
such as human-readable error text or trace fields may also be present. Clients
shall classify terminal task failure from `result.status == "Error"` and
`result.details.error_type`, not from the mmrpc top-level error envelope.

T49.16. Poll an in-progress withdrawal task. The mmrpc response shall contain a
top-level `result` object whose `status` is `InProgress` and whose `details`
contains a progress value.

T49.17. Complete a withdrawal successfully and poll its status. The mmrpc
response shall contain a top-level `result` object whose `status` is `Ok` and
whose `details` is the transaction-details object, including `tx_hex`,
`tx_hash`, `from`, `to`, `total_amount`, `fee_details`, `coin`, `internal_id`,
and `transaction_type`.

T49.18. Force a withdrawal task to fail after init, for example by using an
invalid sender selector on an HD wallet. The mmrpc response for the status call
shall still contain top-level `result`; inside that result, `status` shall be
`Error` and `details.error_type` shall identify the withdrawal error.

T49.19. Poll a missing or already-forgotten task. The response shall be an
mmrpc error response, not a successful task-status object.

## 49.5 User action and cancellation

R49.21. `task::withdraw::user_action` shall accept:

- `task_id` (integer, required) -- task identifier returned by R49.10.
- `user_action` (object, required) -- hardware-wallet action payload for the
  action currently requested by R49.18.

R49.22. For the EVM Trezor task path, `user_action` shall accept the matching
public action payload for the current Trezor request:

- `{"action_type": "TrezorPin", "pin": "<pin-matrix-response>"}`
- `{"action_type": "TrezorPassphrase", "passphrase": "<passphrase>"}`

Submitting a mismatched Trezor action for the current request shall fail with a
structured task-action error identifying the expected action type.

R49.23. `user_action` shall be meaningful only while the task is in the
`UserActionRequired` state. Submitting a user action for a task that is not
waiting for that action shall fail with a structured task-action error. Pure
software-signing withdrawals shall not require a `user_action` round trip.

R49.24. `task::withdraw::cancel` shall accept `task_id` and attempt to abort an
in-flight withdrawal task. Cancelling a task that has already reached a
terminal state shall fail with the standard cancel-task terminal-state error.

T49.20. Drive an EVM Trezor/hardware-wallet withdrawal task to
`UserActionRequired` with a PIN request, submit
`{"action_type": "TrezorPin", "pin": "<pin-matrix-response>"}` through
`task::withdraw::user_action`, and continue polling. The task shall leave the
awaiting-user-action state and either progress or terminate.

T49.21. Drive an EVM Trezor/hardware-wallet withdrawal task to
`UserActionRequired` with a passphrase request, submit
`{"action_type": "TrezorPassphrase", "passphrase": "<passphrase>"}` through
`task::withdraw::user_action`, and continue polling. The task shall leave the
awaiting-user-action state and either progress or terminate.

T49.22. Submit a Trezor passphrase action while the withdrawal task is awaiting
a Trezor PIN, or submit a Trezor PIN action while the task is awaiting a Trezor
passphrase. The call shall fail with a structured task-action error identifying
the expected action type.

T49.23. Submit `user_action` for a software-signing withdrawal task that is not
awaiting user input. The call shall fail with a structured task-action error.

T49.24. Cancel an in-progress withdrawal task, then poll its status. The task
shall not later return a public cancellation status; a status poll shall fail
as an unknown or unavailable task according to R49.14.

## 49.6 Completed transaction payload

> **UTXO input bookkeeping (cross-reference).** For a UTXO coin, whether the
> withdrawal path records the inputs its transaction spends, how the
> candidate inputs are listed, and what a refused broadcast looks like are
> bound by [Chapter 38](38-utxo-coin-maintenance-and-features.md) §38.5B
> (cleared by the Dirty Gate on 2026-10-30), not here.

R49.25. A successful direct `withdraw` response and a successful
`task::withdraw::status` terminal payload shall use the same transaction-details
object. A completed withdrawal shall include at least:

- `tx_hex`
- `tx_hash`
- `from`
- `to`
- `total_amount`
- `spent_by_me`
- `received_by_me`
- `my_balance_change`
- `block_height`
- `timestamp`
- `fee_details`
- `coin`
- `internal_id`
- `transaction_type`

`kmd_rewards` may also be present when the coin family supports it. Consumers
shall treat `tx_hex` and `tx_hash` as mandatory for a completed withdrawal
transaction and shall use the remaining metadata for history, balance, and
confirmation display.

R49.26. The field set of R49.25 is a **minimum**, not a closed set. A coin
family may bind *additional* top-level fields on the same transaction-details
object, and a consumer shall ignore a field it does not recognise rather than
treat it as a protocol error. Such an addition is conformant only while it is
strictly additive: it shall not remove a R49.25 field, shall not change an
existing field's name, JSON type, or meaning, and shall not make `tx_hex` or
`tx_hash` optional for the coin that adds it.

The one coin family that presently uses R49.26 is Siacoin, whose native
transaction serialisation is JSON text rather than a binary encoding. It
carries the signed transaction twice: in the mandatory `tx_hex` of R49.25, as
hex of that JSON text, and additionally in a top-level `tx_json` object holding
the same JSON unencoded. That carrier pair, its precedence when the transaction
is fed back to the legacy broadcast method, and the Sia-specific
`transaction_type` and `internal_id` values are bound by
[Chapter 20](20-siacoin-integration.md) §20.9.1-§20.9.2 (R-W6 through R-W11),
not by this chapter. `tx_json` is absent for every other coin family, and its
absence is not an error.

> **Sign-only gasless result (pointer, 2026-11-19).** The sign-only result of
> the Tron gasless rail is a second result, after the unsigned results of
> [Chapter 36](36-tendermint-v2-activation-rpcs.md) R36.14.17, that carries
> neither `tx_hex` nor `tx_hash`: nothing in it can be broadcast, and its
> additional top-level members hold an off-chain authorization instead. Those
> members are stated by [Chapter 63](63-tron-gasfree-fee-delegation.md) §63.8A
> (R25-R28). R49.25's "mandatory for a completed withdrawal transaction" does
> not reach that result. §63.8A passed the KDF Dirty Gate on 2026-11-19.

> **Gasless submission (pointer, 2026-11-21).** What the reference has of
> submitting and tracing a signed gasless authorization -- no RPC does either;
> three task progress values are declared and never reported; the task cancel
> has no gasless-specific part -- is stated by
> [Chapter 63](63-tron-gasfree-fee-delegation.md) §63.8B (R30-R35), with the
> wire form of the three values in R33. §63.8B passed the KDF Dirty Gate on
> 2026-11-21.

> *Status note (2026-11-22, Reloaded-original), gasless submission on the task
> route.* For a gasless TRON withdraw the task route now goes further than the
> direct method: it submits the signed authorization and follows the transfer
> ([Chapter 63](63-tron-gasfree-fee-delegation.md), the status note after
> D63.9). Three statements of this chapter are qualified for that rail:
>
> - the task status vocabulary also has `SubmittingGaslessAuthorization`,
>   `WaitingForGaslessProvider` and `WaitingForGaslessSettlement`; the last
>   two are objects with one member, not bare strings (chapter 63 R33);
> - the terminal payload of the task is the sign-only result with the fee
>   details' `trace_id` filled and a top-level `tx_hash`, the hash of the
>   provider's transaction; it has no `tx_hex`;
> - so the direct result and the task result of R49.25 and T49.25 are not the
>   same object on this rail: the direct method answers the sign-only result.
>
> `task::withdraw::cancel` (R49.24) has no gasless-specific part: before the
> submit request is sent it stops everything, afterwards it only stops the
> waiting.

T49.25. For the same supported coin family and signing policy where both direct
`withdraw` and task withdrawal are supported, compare a successful direct
`withdraw` result with the `details` payload of a successful task withdrawal.
Both shall expose the same transaction-details field contract.

T49.26. For a coin family that binds an additional field under R49.26, complete
a withdrawal through both the direct `withdraw` method and the task path and
confirm that the R49.25 minimum field set is present and unchanged in both, that
`tx_hex` and `tx_hash` are non-empty, and that the additional field appears in
both payloads. Repeat for a coin family that binds no additional field and
confirm the extra field is simply absent and no error is raised.

R49.27. *Sender selection per coin family under a global-HD login (reference
contract).* *(Passed the KDF Dirty Gate on 2026-11-04, measure 0.01; Spec Reader 2026-11-04, rows
`v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A, identical at both.)*
Beyond R49.3--R49.5: the SLP token withdraw spends with its platform coin's
activated key and fails a request that carries `from` with the
unsupported-operation discriminant; the shielded coin is served by the task
route only (chapter 39 R39.5A.2) and fails `from` and `fee` the same way;
the Sia withdraw spends from the coin's single address and **ignores** `from`
entirely (chapter 20 R-W1); the Tendermint withdraw accepts `from` as an HD
selector and signs with the key derived at that path, and spends from the
activated key when `from` is absent. Chapter 05 §5.9B tabulates the keys
behind these addresses.

T49.27. Under a global-HD login: an SLP withdraw with `from` and a shielded
task withdraw with `from` shall each fail with the unsupported-operation
discriminant; a Sia withdraw with a `from` selector shall succeed from the
coin's single address exactly as without it; a direct UTXO `withdraw` without
`from` shall fail with the sender-not-found discriminant under the reference
contract (Reloaded's direct `withdraw` serves an HD UTXO wallet since plan
`hd-key-unification` item H5 and, like its task route, uses the coin's
activated address when `from` is absent, R49.4 -- the test shall state which
contract it asserts).

R49.27a. *Wire form of the unsupported-operation refusal (reference
contract).* *(Passed the KDF Dirty Gate on 2026-11-04, measure 0.01; Spec Reader 2026-11-04, rows
`v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A, identical at both
except where a row is named.)* Every "unsupported" refusal of R49.27 is one
arm of the structured withdrawal error of R49.20, and the arm is **shared**:
there is no per-feature discriminant. Its wire form is

- `error_type`: the wire constant `UnsupportedError`;
- HTTP status **400** on the direct `withdraw` method, where the error is
  the mmrpc error envelope; on the task route the same object arrives in
  `result.details` of a status poll whose `status` is `Error` (R49.20);
- `error_data`: **present**, a plain JSON string of free human-readable text
  naming the refused operation. The wording is not contract; a client shall
  classify by `error_type` alone and never parse `error_data`.

The refusals that answer this discriminant at the reference are: (a) `from`
on an SLP token withdraw; (b) `fee` on a shielded task withdraw and
(c) `from` on a shielded task withdraw (checked in that order, `fee` first);
a UTXO-family withdraw whose activated key is a WalletConnect signer or, in
a WASM build, a browser-extension signer (signing is not available to the
family); the legacy direct `withdraw` of an EVM coin under a hardware-wallet
key (the task route of chapter 50 is required); an EVM withdraw under a
WalletConnect key for a coin configured without a chain identifier; and, at
the `v3.0.0-beta` row only, a TRON withdraw that carries `memo`, or runs
under a hardware-wallet, WalletConnect or browser-extension key. A Sia
withdraw **never** answers it for `from` -- the selector is ignored, as
R49.27 records; Sia's one arm fires for a key policy other than single-key
or global-HD, which Sia activation already refuses, so it is unreachable in
practice. Refusals that are **not** this arm and carry their own
discriminant, all HTTP 400: a missing required sender
(`FromAddressNotFound`, T49.27), a sender selector that does not resolve
(`UnexpectedFromAddress`), an unknown HD account (`UnknownAccount`), a fee
descriptor of a type the coin does not take (`InvalidFeePolicy`, chapter 38
R38.6.6l/R38.6.6m), fee values the coin rejects (`InvalidFee`), and a
destination that does not decode (`InvalidAddress`, chapter 39 R39.5A.2).

T49.27a. *(Reloaded-original.)* Against mocked backends: an SLP token
`withdraw` carrying `from` shall answer HTTP 400 with
`error_type: "UnsupportedError"` and a string `error_data`; a shielded
`task::withdraw::init` carrying `fee`, and another carrying `from`, shall
each reach `status: "Error"` with `details.error_type == "UnsupportedError"`
and a string `details.error_data`; a Sia withdraw carrying `from` shall
succeed; an SLP withdraw with an EVM-form fee descriptor shall answer
`InvalidFeePolicy`, not `UnsupportedError`; and the direct UTXO withdraw of
T49.27 without `from` shall answer `FromAddressNotFound`, not
`UnsupportedError`, where the test asserts the reference contract. Each
assertion shall compare the discriminant and the JSON type of `error_data`
only, never the text.

> **Compatibility row (this repository, 2026-11-05; not corpus-sourced).**
> **Parity** since PR #236 for the SLP row and for the hardware-wallet and
> browser-extension rows that Reloaded serves. An SLP token `withdraw` that
> carries `from` answers `UnsupportedError`. So do the direct `withdraw` of an
> EVM coin under a Trezor key, a TRON withdraw under a Trezor key and, on a
> browser build, a TRON withdraw under MetaMask (chapters 47 and 50), each with
> its former text kept in `error_data`. Before, Reloaded ignored `from` on an
> SLP withdraw and spent from the platform coin's activated key, and it
> answered the Trezor and MetaMask cases with its own discriminants
> `UnsupportedUnderTrezor` and `UnsupportedUnderMetamask` (historical). The
> shielded rows, and the other refusals R49.27a lists, are not covered by this
> row. No peer observes the discriminant, so arm 1 of
> `docs/COMPAT_SWITCHES.md` "The default-side rule" does not bind the default,
> and the change has no switch.
>
> **Shielded rows (this repository, 2026-11-05; not corpus-sourced).** **Parity**
> since PR #256. A shielded withdraw that carries `fee` answers `UnsupportedError`,
> and so does one that carries `from`, with `fee` checked first, on the direct
> method and on `task::withdraw::init` alike. Before, Reloaded answered `fee`
> with an internal error (HTTP 500) and ignored `from`, spending from the
> wallet's own address. Tests:
> `z_coin::z_note_lock_tests::withdraw_unsupported`. As for the SLP row, no peer
> observes the discriminant, and the change has no switch.

R49.27b. *The `from` selector of a UTXO-family withdraw: what it must name
(reference contract).* *(Spec Reader 2026-11-07, rows `v2.6.0-beta` and
`v3.0.0-beta` of chapter 02 §2.15A, identical at both; **passed the KDF
Dirty Gate on 2026-11-07**, measure 0.02.)* The
direct `withdraw` method and `task::withdraw::init` resolve the sender of a
UTXO-family (UTXO, QTUM, BCH) withdraw in one shared step, so the following
holds on both routes alike, with every refusal an HTTP 400 arm of the
structured withdrawal error of R49.20:

1. *Single-key login.* An explicit `from` is refused with
   `UnexpectedFromAddress`, **whatever it names**: the selector is not
   compared with the login's address, so a selector that names the login's
   own single address -- in the address-id form or the derivation-path form
   -- is refused exactly like any other. There is no "accept as no-op". This
   is R49.3, which the reference satisfies on both routes.
2. *HD login, `from` absent.* `FromAddressNotFound` (R49.4's reference note).
3. *HD login, `from` present.* The selector is first turned into an account,
   chain and index: a derivation-path form that is not a standard
   five-level address path, or whose coin type is not the coin's, answers
   `UnexpectedFromAddress`. The account must exist in the wallet, else
   `UnknownAccount` with `account_id`. The address must be **already known**
   -- its index below the chain's known-address count -- else
   `UnexpectedFromAddress`; the step derives the address to report it in the
   error text but records nothing, so a withdraw never adds an address to the
   wallet (chapter 05 R35a item 4). A chain the coin does not support is an
   internal-class failure. When all three hold, the key at the selected path
   signs and change returns to the selected address (R49.27).

> **Compatibility (this repository, 2026-11-07; not corpus-sourced).** R49.3
> already requires item 1; whether Reloaded's direct `withdraw` and task route
> both refuse a selector that names the single address, rather than accepting
> it as a no-op, is for the clean side to confirm against this repository's
> code when plan `hd-key-unification` item H5.1 is implemented. Items 2 and 3
> are the contract behind T49.5 and T49.18.

> **As built (2026-11-07, plan item H5.1, which also covers H5.5).**
> `refuse_from_for_single_key` (`utxo_withdraw.rs`) answers any explicit
> `from` with `UnexpectedFromAddress` for a coin with a single-address
> derivation method. The task route's `get_withdraw_iguana_sender` and the
> direct route's `StandardUtxoWithdraw::new` share it. The direct `withdraw`
> of the UTXO standard coin, of QTUM and of BCH therefore refuses a selector
> that names the login's own address, in either form, before any unspent
> output is listed. Before H5.1, the direct route ignored `from`. Tests:
> - `t49_27b_single_key_direct_withdraw_refuses_from_utxo_standard`, `_qtum`
>   and `_bch`;
> - `t49_27b_single_key_shared_sender_step_refuses_from`;
> - the HD refusal tests `t49_6_direct_*`.

T49.27b. *(Reloaded-original; passed the KDF Dirty Gate together with
R49.27b on 2026-11-07.)* Under an iguana login, a direct `withdraw` and a task withdraw
that each carry `from` naming the login's own address (address-id form, then
derivation-path form) answer `UnexpectedFromAddress`, HTTP 400, on the
direct route and in `details.error_type` on the task route; under an HD login
with three known external addresses in account `0`, a `from` naming
`address_id: 3` answers `UnexpectedFromAddress` and `account_id: 1`
answers `UnknownAccount`, and `account_balance` afterwards still lists three
addresses.

> *Reloaded status (clean side, 2026-11-16):* the structured withdrawal error
> `Transport` answers HTTP **502** on the direct `withdraw` method, on
> `withdraw_nft` and on the start request of `task::withdraw::init` (the
> maintainer's decision of 2026-11-16, aligning with the reference as chapter
> 43 R43.1D.2 records it; it answered 500 before). Inside a status poll the
> error object has no HTTP status of its own (R49.20). The other statuses of
> the error are unchanged.

## 49.7 Provenance Footer

- *Inputs:* the project's own revision history and current tree (the
  already-shipped direct `withdraw` method and `task::withdraw::*` family
  this chapter documents as-built -- by public wire contract only, no code
  transcribed); the shared mmrpc-2.0 task pattern (`init`/`status`/
  `user_action`/`cancel`, the standard task-status envelope) already
  established by sibling `task::` families; [Chapter 35](35-evm-v2-activation-rpcs.md)
  R35.1.4/R35.3.2 (the Trezor hardware policy this chapter's sender
  selection and `user_action` surface accommodate); [Chapter 50](50-evm-trezor-signing.md)
  R50.1-R50.4 (the EVM Trezor withdrawal path built directly on this
  chapter's wire); [Chapter 20](20-siacoin-integration.md) §20.9.1-§20.9.2
  (the Siacoin transaction-carrier and record-identity fields this chapter's
  R49.26 admits as the one present use of an additional coin-family field).
- *Amendment (2026-11-04) -- R49.4, its divergence note, and T49.5.* They
  now state the shipped default sender for an HD UTXO task withdrawal that
  omits `from`. Reloaded-original. *Inputs:* this repository's own withdraw
  sender selection and `RELOADED_VS_GLEEC.md`. No reference implementation
  was consulted for this amendment, and it needs no Dirty Gate pass.
- *Permitted-input classes used:* baseline/as-built source (the shipped
  withdraw wire and shared task-status envelope pattern); cross-chapter
  contracts (Chapters 20, 35, 50); Interop / wire-and-API-bound reuse (R29/R31)
  for the dictated request/response field names and task-status vocabulary.
- *Sibling-allowlist consultations:* [Chapter 20](20-siacoin-integration.md),
  [Chapter 35](35-evm-v2-activation-rpcs.md),
  [Chapter 50](50-evm-trezor-signing.md).
- *Forbidden corpus:* consulted **only** for the fact that one coin family's
  deployed reference response carries an additional top-level transaction
  carrier alongside the R49.25 minimum field set -- the fact R49.26 generalises.
  The carrier's own wire detail is recorded in
  [Chapter 20](20-siacoin-integration.md) §20.9.1, not here. No discretionary
  expression crosses into this chapter.
- *Cross-reference added 2026-10-30.* The pointer note at the head of §49.6
  to [Chapter 38](38-utxo-coin-maintenance-and-features.md) §38.5B was added
  by the Spec Reader in the pass that wrote §38.5B. It carries no reference
  content of its own; the facts it points to are recorded, and their
  clearance status tracked, in chapter 38 §38.9.
- *Scoped addition (2026-11-04) -- the reference-behavior note under R49.4,
  R49.27 and T49.27.* **KDF Dirty Gate: PASS on 2026-11-04, measure 0.01.** *Inputs:* the forbidden
  corpus at the rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A,
  identical at both, consulted **only** to establish the sender resolution of
  the direct and task withdraw routes under a global-HD login per coin family
  (UTXO-family, SLP, shielded, Sia, Tendermint): when `from` is required,
  refused or ignored, which key signs, and where change returns. Behavior and
  dictated request members only; no private identifier, function body, helper
  decomposition, error, log or comment text was reproduced. The compatibility
  sentences rest on this repository's own documents; T49.27 is
  Reloaded-original.
  *Dirty Gate clearance (chapter 01 T1, R40).* PASS on 2026-11-04, measure
  0.01, no findings. *Extent:* the sender resolution of the direct and task
  withdraw routes under a global-HD login, per coin family, at `v3.0.0-beta`
  with `v2.6.0-beta` as cross-check; for the whole batch, 30 source files and
  one dependency manifest were read at `v3.0.0-beta`, 29 of them checked by
  hash against the tagged states of both rows. *Method:* side-by-side reading
  of the compared regions against every added or changed line, plus that hash
  check; the gate script was not run because the candidate has no code blocks.
  *Measure:* 0.01, read against the standard that any discretionary finding
  fails a file; dictated-interop and public-surface tokens were excluded from
  the measured set.
- *Scoped addition (2026-11-04) -- R49.27a and T49.27a.* **KDF Dirty Gate:
  PASS on 2026-11-04, measure 0.01.** *Inputs:* the forbidden corpus at the rows `v2.6.0-beta` and
  `v3.0.0-beta` of chapter 02 §2.15A, consulted **only** to establish the
  wire form of the withdraw family's unsupported-operation refusal -- the
  `error_type` discriminant, the HTTP status, the presence and JSON type of
  `error_data`, which refusals share the discriminant at each row and which
  carry a distinct one. The discriminant strings are externally visible
  inter-operability surface (chapter 01 R11, first carve-out class) and are
  recorded as wire constants under Interop / wire-and-API-bound reuse
  (R29/R31). No private identifier, function body, helper decomposition,
  error, log or comment text was reproduced; the human-readable text of
  `error_data` is deliberately not recorded. T49.27a is Reloaded-original.
  *Dirty Gate clearance (chapter 01 T1, R40).* PASS on 2026-11-04, measure
  0.01, no findings. *Extent:* the withdrawal-error wire contract and the
  withdraw entry points of the SLP token, shielded, Sia, UTXO-family and EVM
  and TRON coin families, at `v2.6.0-beta` and `v3.0.0-beta`; twelve
  file-states in all. *Method:* reading, with text search at the two tagged states;
  the gate script was not run because the candidate has no code blocks.
  *Measure:* 0.01, read against the standard that any discretionary
  identifier, error, log or comment literal, body or control-flow
  transcription fails regardless of volume; dictated wire surface was
  excluded.
- *Clean-side amendment (2026-11-05) -- the divergence note under R49.4, the
  compatibility clause of the reference-behavior note under R49.4, and
  T49.5.* They now cite the maintainer's decisions BY (the fallback stays a
  documented divergence) and BZ (the direct method with `from`) of
  2026-11-04, recorded in plan `hd-key-unification`. Written by a session
  that never read the corpus, from those decisions and this repository's own
  code. The reference facts of the note are unchanged. It takes no
  forbidden-class input and needs no Dirty Gate pass.
- *Scoped addition (2026-11-07) -- R49.27b, T49.27b and the compatibility
  note under R49.27b.* **KDF Dirty Gate: PASS on 2026-11-07, measure 0.02.** *Inputs:* the forbidden corpus at the rows
  `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A, identical at both,
  consulted **only** to establish how the shared sender-resolution step of
  the UTXO-family withdraw treats an explicit `from` under a single-key login
  (refused regardless of what it names, with which discriminant and status,
  on both routes) and what a `from` must name under an HD login (an existing
  account, an already-known address; which discriminants otherwise; that
  nothing is recorded). Behavior and dictated request members and error
  discriminants only; no private identifier, function body, helper
  decomposition, error, log or comment text was reproduced. The compatibility
  note rests on this repository's own documents; T49.27b is Reloaded-original.
  *Dirty Gate clearance (chapter 01 T1, R40).* PASS on 2026-11-07, measure
  0.02, no findings. *Extent:* UTXO-family withdraw sender resolution on the
  direct and task routes, at `v3.0.0-beta` with `v2.6.0-beta` as cross-check;
  for the whole batch, about 24 source files were read in full or in the
  relevant regions at the `dev (as of 2026-03-27)` row, whose source tree is
  identical to `v3.0.0-beta`, and the same modules were diffed against
  `v2.6.0-beta`. *Method:* reading, with mechanical cross-checks (diffs
  between the tabled states; pattern searches of the added lines for paths,
  identifiers and markers); the gate script was not run because the candidate
  has no code blocks. *Measure:* 0.02, read against the standard that any
  discretionary finding fails a chapter; dictated-interop and public-surface
  tokens were excluded from the measured set.
- *Clean-side amendment (2026-11-05) -- PR #236.* A session that never read
  the corpus added the compatibility row under T49.27a. It rests on R49.27a as
  gated above and on this repository's own code, takes no forbidden-class
  input, and so does not engage chapter 01 R38.
- *Clean-side amendment (2026-11-06) -- R49.4, its divergence note, the
  compatibility clause of the reference-behavior note under R49.4, T49.5 and
  T49.27.* They record decision CU of 2026-11-06 (the default sender without
  `from` is the coin's activated address, the address at `path_to_address`)
  and decision BZ (the direct method serves an HD UTXO wallet), both in plan
  `hd-key-unification`. Written by a session that never read the corpus,
  from those decisions and this repository's own code. The reference facts
  of the note under R49.4 are unchanged. It takes no forbidden-class input
  and needs no Dirty Gate pass.
- *Scoped addition (2026-11-08) -- §49.2A (R49.28 -- R49.31, the Reloaded
  status note, D49.1, T49.28 -- T49.30) and the pointer sentences added to the
  cross-reference note under R49.1.* **KDF Dirty Gate: PASS on 2026-11-08,
  measure 0.03, no findings** (chapter 01 R40; the attestation at the end of
  this item closes it). *Inputs:* the forbidden corpus at the rows
  `tendermint-priority-fee (as of 2025-07-24)` and `dev (as of 2025-07-18)` of
  chapter 02 §2.15A, consulted **only** to establish the wire shape of the
  priority Cosmos fee descriptor (tag, members, the four level strings), which
  requests accept it, how a level resolves to a price and what an unhonorable
  level does; and the rows `v2.6.0-beta` and `v3.0.0-beta`, consulted **only**
  to confirm the explicit Cosmos descriptor's tag and members, that it is
  accepted by the same requests, that its amount is simulation-derived, that a
  foreign fee form is ignored without error, and that neither released row
  carries the priority form. The draft's review state is recorded as a fact
  only. Behavior and dictated request members, tag values and error
  discriminants only; no private identifier, function body, helper
  decomposition, error, log, comment, test body or review text was reproduced.
  The Reloaded status note, D49.1 and T49.30 rest on this repository's own
  tree and documents and are Reloaded-original. *Dirty Gate clearance (chapter
  01 T1, R40):* PASS, 2026-11-08. Extent: the Tendermint fee-computation and
  fee-descriptor surface — the Cosmos withdraw, staking and IBC fee
  descriptors, the swap fee-policy RPC pair and its policy enum, and the
  Tendermint protocol descriptor's gas-price members — compared at the row
  tendermint-priority-fee (as of 2025-07-24) against its base row dev (as of
  2025-07-18) over the complete difference between those two states (nine
  source files, two of them test files), together with the public description,
  two review comments and three discussion comments of the draft pull request
  those rows record; and at the rows v2.6.0-beta and v3.0.0-beta for the
  released fee-policy method strings, request member and enum values, the
  explicit Cosmos fee descriptor, the handling of a foreign fee form on a
  Cosmos request, and the staking and IBC gas-limit defaults. Method: reading
  of the full inter-state difference and of the release-state passages,
  combined with mechanical text search of the candidate's added lines against
  identifier, numeric-constant, string-literal, name and number lists drawn
  from the compared states; no code-block tool run was needed (the candidate
  embeds only two one-line JSON wire examples). Measure:
  discretionary-similarity 0.03, read against the per-token forced-vs-free
  standard of chapter 01 R35/R39 (dictated wire, config, error-discriminant
  and contract-constant tokens excluded; FAIL on any private identifier, body
  or control-flow transcription, error/log wording, internal module tree or
  internal test name) — below threshold, PASS.
- *Clean-context addition (2026-11-09, forbidden corpus not consulted):* the
  recorded resolution of D49.1, the dated status notes after R49.30 and
  T49.30 (the decided behavior; the cleared text above them is unchanged), the
  as-built note of §49.2A with its test-coverage sentence, and the two
  clean-side notes after the cross-reference under R49.1 and the Reloaded
  status note describe the maintainer's decision of 2026-11-09 and this repository's code.
  They take no forbidden-class input, so chapter 01 R38 is not engaged and no
  gate pass is required.
- *Status note added 2026-11-16 (before §49.7).* Reloaded-original, clean side:
  it records the maintainer's 2026-11-16 decision on the `Transport` status;
  no forbidden-class input, chapter 01 R38 not engaged.
- *Scoped addition (2026-11-19, Spec Reader round 0.5.0-15) -- §49.2.1
  (R49.32 -- R49.34, the Reloaded status note, the code-quality finding,
  T49.31, T49.32) and the status note after R49.5.* **KDF Dirty Gate:
  PASS on 2026-11-19, measure 0.02, no findings** (chapter 01 R40; the
  attestation closes this item). *Inputs:* the forbidden corpus at the rows
  `v2.6.0-beta`,
  `v3.0.0-beta` and `main (as of 2026-10-07)` of chapter 02 §2.15A, identical
  on this surface at all three, consulted **only** to establish, for an EVM
  platform under an HD wallet (software global HD and the `Trezor` policy),
  which tickers the per-address balance maps of `get_new_address`,
  `account_balance`, `task::account_balance::init` and
  `task::scan_for_new_addresses::init` carry, what an address must show to
  count as used by the scan, how those answers render an address, and how
  `from` on an ERC-20 withdraw is resolved on the direct and task routes:
  against which HD wallet, with which discriminants when it does not
  resolve, and what is recorded. Behavior and dictated request and response
  members, error discriminants and the public EIP-55 address form only; no
  private identifier, function body, helper decomposition, error, log,
  comment or test text was reproduced. The Reloaded status note, the
  code-quality finding, T49.31 and T49.32 rest on this repository's own tree
  and are Reloaded-original. No row was added to chapter 02 §2.15A: all three
  states read already have rows. *Dirty Gate clearance (chapter 01 T1,
  R40):* PASS, 2026-11-19, measure 0.02, no findings, in a main pass and a
  delta pass after one sentence of the chapter 21 note was narrowed; the
  pointer in chapter 35 and the note in chapter 21 passed with this item.
  *Extent:* the EVM-family HD wallet surface: the per-address balance maps
  of the HD address methods for platform and token tickers, the scan's
  used-address criterion (EVM and TRON), the address form in HD answers,
  the resolution and refusals of the withdraw `from` selector on the direct
  and task routes, and the platform HD wallet shared with a token at
  activation; the row `v3.0.0-beta` in full, `v2.6.0-beta` on the same
  points for EVM, and `main (as of 2026-10-07)` confirmed equal to
  `v3.0.0-beta`. *Method:* reading, a per-token forced-versus-free
  inventory and a targeted phrase search; the repository's clean-room gate
  tool was not applicable because the additions embed no code blocks.
  *Measure:* 0.02, on the discretionary-expression basis.
- *Pointer added 2026-11-19 (Spec Reader round 0.5.0-16) -- after R49.26.*
  It names chapter 63 §63.8A (R25 -- R28) and states that the members
  R49.25 makes mandatory do not reach the sign-only result; it travels with
  chapter 63 §63.8A for the KDF Dirty Gate. **KDF Dirty Gate: PASS on
  2026-11-19, measure 0.01, no findings**, as recorded for §63.8A in chapter
  63's provenance footer.
- *Status note added 2026-11-20 (after the fee-rail pointer of §49.2).*
  Reloaded-original, clean side: it records the two request members, the
  `Gasless` error arm and the two task progress values as built; no
  forbidden-class input.
- *Status note added 2026-11-20 (TRON switched on; after the note of the
  item above).* Reloaded-original, clean side: it corrects, from chapter 21
  D6 and this repository's code, what that note says about TRON being
  switched off; no forbidden-class input. No cleared sentence was edited.
- *Pointer added 2026-11-21 (Spec Reader round 0.5.0-19) -- after the
  sign-only gasless result pointer of 2026-11-19.* It names chapter 63
  §63.8B (R30 -- R35) and R33 for what the reference has of submitting
  and tracing a signed gasless authorization; it travels with chapter 63
  §63.8B for the KDF Dirty Gate. **KDF Dirty Gate: PASS on 2026-11-21,
  measure 0.02, no findings**, as recorded for §63.8B in chapter 63's
  provenance footer.
- *Status note added 2026-11-21 (after the note on the ERC-20 `from` under
  HD).* Reloaded-original, clean side: it records the balance maps of an EVM
  platform ticker as built; no forbidden-class input. No cleared sentence was
  edited.
- *Status note added 2026-11-22 (gasless submission on the task route; after
  the gasless submission pointer of 2026-11-21).* Reloaded-original, clean
  side: it records, from chapter 63 and this repository's code, the three
  task progress values, the terminal payload of the task and the difference
  between the direct and the task result on the gasless TRON rail; no
  forbidden-class input. No cleared sentence was edited.
- *Scoped addition (2026-11-22, Spec Reader round 0.5.0-21) -- §49.2.2
  (R49.35 -- R49.37, the two code-quality findings, the Reloaded status
  note, T49.33 -- T49.35) and the status note of 2026-11-22 in §49.2.1.*
  **KDF Dirty Gate: PASS on 2026-11-22, measure 0.03, no findings** (chapter
  01 R40; the attestation closes this item). *Inputs:* the forbidden corpus at
  the rows `v2.6.0-beta`, `v3.0.0-beta` and `main (as of 2026-10-07)` of
  chapter 02 §2.15A, consulted **only** to establish, for an EVM platform
  under an HD wallet: the JSON type of the page and account balance totals
  of `account_balance` and `task::account_balance::init`; when the address
  scan at activation runs, which tokens take part in it, what an address
  must show to count as used, which entries its report lists and with
  which balance member, and what it records; and, for `get_new_address`
  and `task::get_new_address::init`, the order of recording and balance
  query, what stays recorded when the query fails, and which error
  discriminants and HTTP statuses the caller receives. Behavior and
  dictated request and response members and error discriminants only; no
  private identifier, function body, helper decomposition, error, log,
  comment or test text was reproduced. The Reloaded status note and T49.33
  -- T49.35 rest on this repository's own tree and are Reloaded-original.
  No row was added to chapter 02 §2.15A: all three states read already
  have rows. The pointers of the same date in chapter 35 (after R35.1.3)
  and chapter 05 (after R54) travel with this item.
  *Dirty Gate clearance (chapter 01 T1, R40):* PASS, 2026-11-22, measure 0.03,
  no findings, in a single pass; the chapter 02 §2.15A rows were verified.
  *Extent:* the HD wallet subsystem as §49.2.1 -- §49.2.2 of this chapter,
  chapter 35 R35.1.3 and R35.1.6 and chapter 05 R54 scope it -- the
  account-balance and new-address commands and their task forms, the
  activation balance report and its address scan, the EVM used-address test,
  the recording of the address count, the hardware address confirmation, and
  the mapping of EVM node failures to balance-error discriminants -- at the
  row `v3.0.0-beta` (about twelve source files read) and the row `v2.6.0-beta`
  (through the difference between the rows, plus its differing error mapping);
  the row `main (as of 2026-10-07)` was compared commit to commit and is
  identical in this subsystem; on the candidate side, the 261 added lines.
  *Method:* reading plus mechanical per-token occurrence counts (29 tokens) at
  both release rows, with a forced-versus-free test; no word-shingle
  comparison was run, and the repository's clean-room gate tool was not
  applicable because the additions embed no code blocks. *Measure:* 0.03, on
  the discretionary-expression basis.
- *Status note added 2026-11-22 (after the Reloaded status of §49.2.2).*
  Reloaded-original, clean side: it records the per-ticker totals, the scan
  at activation and the rescan of an account with no known address as built,
  with the two divergences the maintainer decided on 2026-11-22, written from
  the cleared text of §49.2.2 and this repository's code; no forbidden-class
  input, chapter 01 R38 not engaged. No cleared sentence was edited.
- *Scoped addition (2026-11-22, Spec Reader round 0.5.0-26) -- §49.2.3
  (R49.38 -- R49.43, the two code-quality findings, the Reloaded status
  note, T49.36 -- T49.39) and the second status note of 2026-11-22 in
  §49.2.1.* **KDF Dirty Gate: PASS on 2026-11-22, measure 0.03, no findings**
  (chapter 01 R40; the attestation closes this item). *Inputs:* the forbidden
  corpus at
  the rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A, with the
  row `main (as of 2026-10-07)` compared by difference only, consulted
  **only** to establish: for the task form of the new-address command, its
  request members and defaults, its init result and init errors, the coin
  kinds it serves, its in-progress and awaiting values and their order, the
  body of the device-confirmation state, the user-action payloads and the
  wait timeout, the completed result, what a cancel does and what stays
  recorded before and after the device confirmation, the error
  discriminants with their data members, how a refusal on the device, an
  unreachable device and a device with another seed are reported, and
  whether the device is asked to display the address per coin family; and,
  for a Sia coin under an HD login, whether the account methods, the
  activation scan policy and an HD activation report exist. Behavior and
  dictated request and response members, status values and error
  discriminants only; no private identifier, function body, helper
  decomposition, error, log, comment or test text was reproduced. The
  Reloaded status note rests on this repository's own tree; T49.36 --
  T49.39 are Reloaded-original. No row was added to chapter 02 §2.15A: all
  states read already have rows. The notes of the same date in chapter 05
  (after the as-built note of R35c), chapter 20 (§20.10 D1) and chapter 21
  (after R21.10B.4) travel with this item.
  *Dirty Gate clearance (chapter 01 T1, R40):* PASS, 2026-11-22, measure 0.03,
  no findings, in a single pass; the chapter 02 §2.15A rows `v2.6.0-beta`,
  `v3.0.0-beta` and `main (as of 2026-10-07)` were checked. *Extent:* the HD
  new-address command in its direct and task forms, the device
  address-confirmation step, the error surface of the task's status, user
  action and cancel, and the hardware error vocabulary, at both release rows;
  the row `main (as of 2026-10-07)` by its difference from `v3.0.0-beta` only;
  1,701 source files of the two release rows (827 and 874) compared
  mechanically, one file read in full and parts of four more; Sia and TRON
  covered by the mechanical comparison only, not by reading; on the candidate
  side, the 390 added lines. *Method:* reading, a per-token lookup of all 60
  identifier-shaped tokens of the additions, and a word-sequence comparison
  (six-word sequences: 0 of 3,902 shared; five-word: 3 of 3,906; four-word: 31
  of 3,910, all common phrases or wire fragments); the repository's clean-room
  gate tool was not applicable because the additions embed no code blocks.
  *Measure:* 0.03, on the discretionary-expression basis.
- *KDF Spec Reader addition of 2027-01-02 (KDF Dirty Gate: PASS on 2027-01-02, measure 0.04;
  gated with the chapter 10 and chapter 38 notes of that date):* the status
  note of that date after the as-built note of 2026-11-22 in §49.2.3. It
  records the maintainer's decision of 2027-01-02 and this
  repository's code. It adds no reference fact: the reference step it names
  is R49.39 item 6, which has already been cleared. No sentence of the
  chapter is changed.

  *Dirty Gate clearance (chapter 01 T1, R40):* PASS on 2027-01-02, measure
  0.04. *Extent:* The balance-event stream at rows `v3.0.0-beta` and
  `v2.6.0-beta` of chapter 02 §2.15A: the `stream::balance::enable` request
  and the families it accepts; the SSE event frame; the UTXO, EVM, Tendermint
  and Z-coin payloads and error events; the watched address set under an HD
  wallet; Electrum script-hash subscription placement and re-subscription; and
  the passing of a new address from the address RPCs to a running stream. At
  `v3.0.0-beta`, 17 source files were examined, 9 in whole and 8 in the part
  concerning this subject; at `v2.6.0-beta` the same subject was compared by
  difference. *Method:* Reading, plus a read-only phrase search of the
  candidate's own prose vocabulary and a check of every code-formatted token
  against the per-token forced-vs-free test; the candidate has no source code
  blocks. *Measure:* 0.04 on the discretionary-expression basis, with
  dictated-interop and public-surface tokens excluded, read against the
  per-identifier judgement standard; the residual comes from the granularity
  of a few behavioral statements, not from any reproduced name, body or
  literal.
