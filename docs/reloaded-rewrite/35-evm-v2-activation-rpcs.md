# Chapter 35 -- EVM (Ethereum) V2 Activation & Token RPC Surface

**Status:** driving-spec (required port). This chapter specifies an **activation
RPC layer** over EVM coin code that already exists in reloaded; it does not
introduce a new coin.

> **One-sentence claim:** the project shall expose the standard Komodo DeFi
> Framework **mmrpc 2.0** activation surface for EVM (Ethereum-family) coins --
> a one-shot "platform coin with tokens" call, a single-token call (and its NFT
> alias), a long-running task variant of each, an on-chain token-info query, and
> read/write of the per-coin swap gas-fee policy -- on top of the EVM coin type
> that reloaded already ships, wire-compatible per method on request fields,
> success shape, `error_type` set, failure-to-`error_type` mapping, `error_data`
> shape, HTTP status and numeric encoding.

> **Treatment:** **T-PORT.** The EVM coin type and its legacy `enable` path are
> present in reloaded (see §35.7). What is required is the **activation
> integration** (the platform-coin-with-tokens and token activation trait
> implementations for the EVM coin/token, the task variants, and the dispatcher
> routes for the method strings named below). The wire contract distilled here
> is the source of truth for that port.

> **Binding scope (R36).** Requirements bind observable behaviour, the public
> mmrpc-2.0 method strings, their request/response JSON field names and types,
> the `error_type` discriminants, the JSON shape of each `error_data`, the HTTP
> status of each mmrpc-level error, and externally *dictated* interop (EVM
> JSON-RPC, EIP-1559 fee semantics, EIP-55 address checksums, ERC-20 contract ABI
> calls, CAIP-style chain identification). The chapter also binds the two
> non-activation EVM coin-layer contracts that the activation surface selects or
> presupposes: the multi-node access contract over the `nodes` list (§35.1.F),
> the per-coin swap gas-fee policy (§35.6) and the byte-level
> contract for reading a serialized EVM transaction the project did not build
> (§35.6A), whose dictated interop is EIP-2718 envelope framing, EIP-2930 and
> EIP-1559 payload layout, EIP-155 replay protection, keccak-256 and secp256k1
> public-key recovery. The human-readable `error` text, `error_path` and
> `error_trace` are **not** bound, except that the two Reloaded-only rules
> R35.1.14 and R35.1.15 constrain what an `error` text or log line may say
> about a node, and the Reloaded-only rule R35.1.17 constrains what any
> rendering of a value may print of a credential. Private Rust types, helper
> decomposition, and internal module structure are informative and are
> **not** bound by this chapter.

> **Sources of truth (binding order).**
> 1. The public Komodo DeFi Framework API reference
>    (`komodoplatform.com/en/docs/komodo-defi-framework/api/`: the v20
>    `coin_activation/enable_eth_with_tokens`, `coin_activation/enable_erc20`,
>    `coin_activation/task_managed/enable_eth`, `non_fungible_tokens/enable_nft`
>    pages, `common_structures/{activation,wallet,nfts,error_types}` and the v20
>    index) **governs where it is explicit**: a field table and its example agree,
>    or an example stands uncontradicted.
> 2. Where the reference is silent, ambiguous or contradicts itself -- including
>    every HTTP status code, which the reference never states -- the observable
>    behaviour of the **GLEEC KDF reference version `v3.0.0-beta`** (the most
>    recent GLEEC release tag available, dated 2026-04-01) governs. That behaviour
>    was established by the KDF Spec Reader and is stated here in behavioural
>    terms only.
> 3. Where the legacy reference `v2.6.0-beta` (netid 8762, AGENTS.md §3) differs
>    on an activation wire shape, an `Upstream divergence (informative)` note
>    records it; the two are not blended.
>
> Each request-field row and error row below carries a **Basis** marker:
> **D** = the public reference is explicit; **G** = the reference is silent,
> ambiguous or self-contradictory and the reference version decides; **D/G** =
> the reference is explicit about part of the contract and the reference version
> decides the rest (the row says which part).

---

## 35.0 Executive summary

EVM coins follow the project's **platform-coin-with-tokens** activation model:
the native gas coin (ETH and other EVM chains) is the *platform coin*, and ERC-20
contracts are its *child tokens*. The NFT pseudo-coin of a platform (ch. 19) is
activated either inline with the platform (`nft_req`, R35.1.4b) or afterwards
through the single-token handler (`enable_nft`, R35.2.4). The surface specified
here is:

| Method string | Tier | Targets | Purpose |
| --- | --- | --- | --- |
| `enable_eth_with_tokens` | mmrpc 2.0 | all (incl. WASM) | activate the EVM platform coin plus an inline batch of ERC-20 tokens (and optionally its NFT pseudo-coin) in one call |
| `enable_erc20` | mmrpc 2.0 | all (incl. WASM) | activate one ERC-20 token against an already-active EVM platform |
| `enable_nft` | mmrpc 2.0 | all (incl. WASM) | alias of the single-token handler for the NFT pseudo-coin (NFT specifics: ch. 19) |
| `task::enable_eth::{init,status,user_action,cancel}` | mmrpc 2.0 (task) | all (incl. WASM) | long-running variant of `enable_eth_with_tokens` |
| `task::enable_erc20::{init,status,user_action,cancel}` | mmrpc 2.0 (task) | all (incl. WASM) | long-running variant of `enable_erc20` (§35.3A) |
| `get_token_info` | mmrpc 2.0 | all | read an ERC-20 contract's on-chain info (symbol, decimals) |
| `get_swap_gas_fee_policy` | mmrpc 2.0 | all | read the per-coin swap gas-fee policy |
| `set_swap_gas_fee_policy` | mmrpc 2.0 | all | set the per-coin swap gas-fee policy |

Two sections of this chapter are not activation RPCs. §35.6 binds the per-coin
swap gas-fee policy, which decides which EIP-2718 transaction form the coin
*emits*; §35.6A binds the contract for *reading* a serialized EVM transaction the
project did not build -- the counterparty-facing side of the same choice, because
a peer whose policy is any non-legacy tier hands us a typed envelope. They sit
here because no other chapter owns the EVM coin layer as a whole, and because the
second is a direct consequence of the first.

**Shared conventions (binding).**

- **Envelope.** All methods use the mmrpc-2.0 request envelope with the method's
  fields directly in `params` (there is no `activation_params` wrapper on the
  platform or task-platform methods). Success is
  `{"mmrpc":"2.0","result":...,"id":...}`; errors use the error envelope
  `error, error_path, error_trace, error_type, error_data, id` with
  `error_type`/`error_data` adjacently tagged and `error_data` **absent** for a
  unit discriminant. The envelope, the `id` echo, and the HTTP-status policy are
  bound once in [Chapter 55](55-coin-activation-wire-contract.md) §55.1.
- **Request-parse failures.** A request that fails to deserialize -- a missing
  required field, a field of the wrong JSON type, an unknown enum value (for
  example `rpc_mode: "Metamask"` or `priv_key_policy: {"type":"Metamask"}` on a
  native build), a malformed address string -- is rejected before activation
  starts with the dispatcher-level `InvalidRequest` discriminant, `error_data` a
  string, HTTP 400 (ch. 55 §55.1). Unrecognised extra fields are **ignored**.
- **Task framework.** `status`, `user_action` and `cancel` of every `task::`
  family in this chapter use the shared task-framework contract of ch. 55 §55.2
  (task-status envelope, `NoSuchTask` / `TaskFinished` with integer
  `error_data`, `user_action`/`cancel` success `"success"`). This chapter binds
  only the per-family `init` request, in-progress / awaiting values, terminal
  result, and terminal error set.
- **Numeric encoding.** Every balance and amount (`spendable`, `unspendable`,
  NFT `amount`) is a JSON **string** holding a decimal number; there are no
  `*_rat` / `*_fraction` companions anywhere in activation. `current_block`,
  `required_confirmations`, `task_id`, `account_index`, `gap_limit`,
  `min_addresses_number`, `gas_station_decimals` and `mm2` are JSON integers.
- **Addresses.** Wallet addresses used as map keys and in `address` fields are
  0x-prefixed EIP-55 checksummed strings (TRON addresses for a TRX platform:
  ch. 21).

---

## 35.1 `enable_eth_with_tokens` -- platform coin with tokens

### 35.1.A Request

R35.1.1 The public RPC `enable_eth_with_tokens` shall activate an EVM platform
coin together with an inline list of ERC-20 tokens in a single mmrpc-2.0 call.
Its `params` object shall accept exactly the fields below (plus any unrecognised
field, which is ignored). "Absent" means the key is missing or `null`.

| Field | JSON type | Required / default | Basis | Effect |
| --- | --- | --- | --- | --- |
| `ticker` | string | required | D | Platform coin ticker. Its coins-config `protocol` must be the EVM platform protocol (`{"type":"ETH","protocol_data":{"chain_id":<integer>}}`, §35.5) or the TRON platform protocol of ch. 21. |
| `nodes` | array of CoinNode | documented as required; absent is treated as empty | D/G | EVM JSON-RPC endpoints, all caller-supplied (no endpoint is embedded). Empty or absent → `AtLeastOneNodeRequired` (G). |
| `nodes[].url` | string | required | D | Endpoint URL. Accepted schemes: `http`, `https` (HTTP JSON-RPC) and `ws`, `wss` (WebSocket JSON-RPC); the transport is selected by the scheme of `url` itself. An unparseable URL or any other scheme → `InvalidPayload` (G). TRX platform: HTTP(S) only (ch. 21). |
| `nodes[].komodo_proxy` | boolean | default `false` | D (examples) | The endpoint sits behind the Komodo signed proxy; requests to it carry the proxy authentication signature derived from the node's P2P identity. The reference's CoinNode *table* names this flag `komodo_auth`; every example and the reference version use `komodo_proxy` (see erratum note). `komodo_auth` is not recognised (ignored). |
| `nodes[].ws_url` | string | ignored | G | Appears in reference examples next to an HTTP `url`; the reference version does not consume it. Shall be accepted and ignored. |
| `erc20_tokens_requests` | array of TokensRequest | required (may be `[]`) | D | Tokens to activate with the platform. Absent → `InvalidRequest`. |
| `erc20_tokens_requests[].ticker` | string | required | D | Token ticker. |
| `erc20_tokens_requests[].required_confirmations` | integer | default: token config value, else the platform's effective value | G | Swap confirmations for this token. The reference table states a default of `3`; the reference version falls back as stated here. |
| `erc20_tokens_requests[].protocol` | coin-protocol object (§35.5) | optional | G | Inline protocol for a **custom token** that is not in the coins config (R35.2.7). |
| `swap_contract_address` | string (0x-hex EVM address) | documented as required; reference version: required unless the coin config marks the coin `wallet_only` | D/G | V1 swap (HTL) contract. Absent for a trading-capable coin, or the zero address → `InvalidPayload`. Ignored for a wallet-only coin. Malformed hex → `InvalidRequest`. |
| `fallback_swap_contract` | string (0x-hex EVM address) | documented as required; reference version: optional | D/G | Fallback V1 swap contract. The zero address → `InvalidPayload` (trading-capable coins). |
| `swap_v2_contracts` | object | optional; mandatory for a trading-capable coin when the node configuration enables trading protocol v2 (`use_trading_proto_v2`) | D/G | Members `maker_swap_v2_contract`, `taker_swap_v2_contract`, `nft_maker_swap_v2_contract`, each a required 0x-hex address string (ch. 17). Missing when mandatory, or any member the zero address → `InvalidPayload`; a missing member → `InvalidRequest`. |
| `contract_supports_watchers` | boolean | default `false` | G | Whether the V1 swap contract supports the watcher protocol. |
| `required_confirmations` | integer | default: coin config `required_confirmations`, else `3` | D/G | Swap confirmations for the platform coin. Maintainer decision (2026-10-11): config, else `3`. The docs table states `3`; the reference version uses config, else `1`; the docs' own BCH page states this config-then-3 rule. Legacy EVM `enable` / `electrum` (ch. 55 §55.4) keep their own default. |
| `requires_notarization` | boolean | default `false` | D | No effect on EVM coins. |
| `mm2` | integer | optional | D/G | Accepted as an unsigned 8-bit integer and not otherwise enforced (G); a non-integer or out-of-range value → `InvalidRequest`. |
| `tx_history` | boolean | default `false` | D | When `true`, background transaction-history preloading for the platform starts after activation (the documented effect). |
| `gas_station_url` | string | optional | D (examples) | Gas-station endpoint used for legacy gas-price estimation. |
| `gas_station_decimals` | integer | default `8` | D | Decimals that denominate the gas-station response in gwei. |
| `gas_station_policy` | object `{"policy": "MeanAverageFast" \| "Average"}` | default `MeanAverageFast` | D | How the gas price is derived from the station response. |
| `swap_gas_fee_policy` | string `Legacy` \| `Low` \| `Medium` \| `High` | default: coin config value, else `Legacy` | G | Initial swap gas-fee policy of the coin (§35.6). Unknown value → `InvalidRequest`. |
| `rpc_mode` | string `Default` \| `Metamask` | default `Default` | D | `Metamask` exists only on the WASM target (R35.1.4a). |
| `priv_key_policy` | tagged object | default `{"type":"ContextPrivKey"}` | D/G | Signing policy (R35.1.4). |
| `get_balances` | boolean | default `true` | D | When `false`, single-address results omit balances (R35.1.3). |
| `nft_req` | object | optional | D/G | Inline NFT activation (R35.1.4b). |
| `path_to_address` | object `{account_id: integer, chain: "External" \| "Internal", address_id: integer}` | default `{account_id: 0, chain: "External", address_id: 0}` | D/G | HD only: which derived address becomes the enabled (swap) address. The reference describes `chain` as an integer but its examples and the reference version use the strings. |
| `gap_limit` | integer | default `20` | D/G | HD only: address gap limit. |
| `scan_policy` | string `do_not_scan` \| `scan_if_new_wallet` \| `scan` | default `scan_if_new_wallet` | D/G | HD only: address-scan policy at activation (semantics as ch. 38 §38.8). |
| `min_addresses_number` | integer | optional | D | HD only: minimum known external addresses per account (semantics as ch. 38 R38.8.5). |

R35.1.1a The fields `tx_history`, `requires_notarization`, `gas_station_url`,
`gas_station_decimals` and `gas_station_policy` are not consumed by the
reference version at all. A malformed value in any of these five fields shall
**not** fail activation; the field is then treated as absent. When well-formed,
`tx_history` and the gas-station fields shall have the documented effect.

> **TRON platform in the `ticker` row (pointer added 2026-11-07).** That the
> reference serves a TRX platform and its TRC20 tokens through this method and
> the `task::enable_eth::*` family, and refuses them on the legacy methods, is
> recorded in [Chapter 21](21-tron-integration.md) §21.4's reference-behavior
> note, which passed the KDF Dirty Gate on 2026-11-07. In this repository the row is a
> target: Reloaded's implementation of this method does not accept the TRON
> platform protocol today, and TRX/TRC20 are reachable only through the legacy
> methods, behind the availability constant
> ([Chapter 55](55-coin-activation-wire-contract.md) D55.5).

> **GasFree provider binding (pointer, 2026-11-08).** The optional
> `tron_gasless_provider` object on this request and its task form,
> and the optional `gasless` object on the TRC20 token-activation
> requests -- valid for TRON platforms only and rejected elsewhere --
> are bound by [Chapter 63](63-tron-gasfree-fee-delegation.md)
> §63.3.1–§63.3.2 (passed the KDF Dirty Gate on 2026-11-08).

*Status note (2026-11-20), the two GasFree members.* Both are read now, for a
TRON platform only (behind `TRON_ACTIVATION_AVAILABLE`, `false`):
`tron_gasless_provider` on this request and on `task::enable_eth::init`, and
`gasless` on each entry of `erc20_tokens_requests`, in the `activation_params`
of `enable_erc20` (R35.2.1) and of `task::enable_erc20::init` (R35.3A.2). An EVM
platform refuses `tron_gasless_provider`, and a token that is not a TRC20 token
refuses an enabled `gasless` block, with `InvalidPayload` (HTTP 400); on
`task::enable_erc20` the refusal is the `Transport` of R35.3A.6 in the task
status. With a provider on the platform, the address entries of the results of
R35.1.3, R35.2.3 and R35.3A.5 also carry `gasfree_address`. The two credentials
of the object are credentials under R35.1.17. Chapter 63 §63.3.1 -- §63.3.3 and
their status notes of 2026-11-20 govern.

*Status note (2026-11-20, Reloaded-original), the two GasFree members with
TRON switched on.* The note above names `TRON_ACTIVATION_AVAILABLE` as `false`.
It is `true` in this tree (the status note of this date after the 2026-11-17
TRON platform note below; chapter 21 D6), so both members are read on a route a
request reaches, and the results carry `gasfree_address` as the note above
states. The gasless withdraw of chapter 63 is not built.

### 35.1.B Activation flow and failure precedence

R35.1.2 Activation shall proceed through the following phases, and when a
request has several faults the reported error shall be the one of the earliest
failing phase:

1. **Policy gate (one-shot only):** a hardware (`Trezor`) `priv_key_policy` is
   rejected (`UnexpectedDeviceActivationPolicy`).
2. **Already active:** `ticker` is already an active coin
   (`PlatformIsAlreadyActivated`).
3. **Platform config:** config entry present and its protocol parseable and of
   the EVM/TRON platform kind (`PlatformConfigIsNotFound`,
   `CoinProtocolParseError`, `UnexpectedPlatformProtocol`). An EVM platform
   protocol without an integer `chain_id` is a protocol parse failure.
4. **Platform construction:** signing-policy preparation (MetaMask session,
   WalletConnect session, hardware context), swap-contract validation, key /
   address derivation (including HD `path_to_address` and the config
   `derivation_path`), node-list validation, and `rpc_mode` / policy consistency.
   No network round trip to the EVM nodes is required in this phase.
5. **Tokens**, batch-wise in three passes, each pass covering every requested
   token in request order before the next pass starts: (a) config/protocol
   resolution (or custom-token validation) of all tokens; (b) platform
   consistency (`PlatformCoinMismatch`) of all tokens; (c) construction of each
   token in turn. The first failing token of the earliest failing pass decides
   the error. A token whose config lacks `decimals` (or declares `0`) has its
   decimals read from the contract on-chain during its construction.
6. **Inline NFT** (when `nft_req` is present).
7. **Result:** chain height, public key, balances (or token tickers) and the NFT
   summary.
8. **Registration** of the platform, its tokens and its NFT pseudo-coin; a
   concurrent registration of the same ticker yields
   `PlatformIsAlreadyActivated`.

A failure in any phase shall leave neither the platform coin nor any of its
tokens or NFT pseudo-coin registered (no partial activation). Activation shall
succeed when, for every request it needs, at least one of the supplied nodes
answers (multi-node failover); a subset of unresponsive nodes is not an error.

*Pointer (2026-11-18).* A `ticker` that is registered but passive (chapter 43
R43.1E.6), and a requested token that is already registered, are the
subject of chapter 43 §43.1F (R43.1F.2 -- R43.1F.5; passed the KDF Dirty
Gate on 2026-11-18); the token and NFT activations of §35.2 against a passive platform
are its R43.1F.6 and R43.1F.8. This pointer binds nothing of its own.

### 35.1.C Success result

R35.1.3 The success `result` is one of two shapes, selected by the platform's
derivation mode and distinguished structurally (untagged union); a client
matches on the fields present.

**(a) Single-address shape** -- used for the context key in Iguana mode and for
the MetaMask and WalletConnect policies:

| Field | JSON type | Presence | Content |
| --- | --- | --- | --- |
| `current_block` | integer | always | Current chain height. |
| `eth_addresses_infos` | object (map) | always | Exactly one entry, keyed by the wallet address, value an AddressInfo whose `balances` (when present) is a single BalanceInfo `{spendable, unspendable}` of the platform coin. |
| `erc20_addresses_infos` | object (map) | always | Exactly one entry, keyed by the same address, value an AddressInfo whose `balances` (when present) is a map *token ticker → BalanceInfo* covering every activated token (an empty object when no tokens were requested). |
| `nfts_infos` | object (map) | **always** | NFT summary: `{}` when `nft_req` was not supplied; otherwise a map keyed `"<token_address>,<token_id>"` whose values carry `token_address`, `token_id` (decimal string), `chain`, `contract_type`, `amount` (decimal string) as bound by ch. 19 §19.6.2. |

AddressInfo carries `derivation_method` (`{"type":"Iguana"}` in this shape),
`pubkey`, and then, depending on `get_balances`:

- `get_balances: true` (default): `balances` is present on both entries;
  `tickers` is absent.
- `get_balances: false`: `balances` is **omitted** from both entries; the
  `erc20_addresses_infos` entry carries `tickers`, a JSON array of the activated
  token tickers (set semantics, order not significant); the
  `eth_addresses_infos` entry carries neither `balances` nor `tickers`.

`pubkey` is the uncompressed secp256k1 public key of the wallet address as
lower-case hex **with** the leading `04` byte and **without** a `0x` prefix
(130 hex characters).

**(b) HD shape** -- used whenever the platform's address is derived
hierarchically: the daemon runs in HD (mnemonic) mode, or the `Trezor` policy
(task path only):

| Field | JSON type | Content |
| --- | --- | --- |
| `current_block` | integer | Current chain height. |
| `ticker` | string | The platform ticker. |
| `wallet_balance` | object | HD wallet-balance report: `{"wallet_type":"HD","accounts":[...]}`; each account carries `account_index` (integer), `derivation_path` (string), `total_balance` (map ticker → BalanceInfo) and `addresses` (array of `{address, derivation_path, chain, balance}` with `balance` a map ticker → BalanceInfo). Each balance map covers the platform ticker and every activated token ticker. Report shape and account/scan semantics are those of the HD activation report shared with the UTXO task family (ch. 55, ch. 38 §38.8). |
| `nfts_infos` | object (map) | **Always** present; `{}` (inline NFT activation is not available in HD mode, R35.1.4b). |

In the HD shape `get_balances` has no effect (balances are always reported)
(G: the reference shows no HD example with `get_balances: false`; the reference
version ignores the flag in HD mode).

> **Pointer (2026-11-19, Spec Reader round 0.5.0-15; travels with chapter 49
> §49.2.1 for the KDF Dirty Gate).** After activation, the HD address
> methods `get_new_address`, `account_balance`, `task::account_balance::init`
> and `task::scan_for_new_addresses::init` carry the same per-address ticker
> set as (b) for a platform ticker, and the token's ticker alone for a token
> ticker. Their address form and the token `from` selector of a withdraw are
> bound by [Chapter 49](49-withdrawal-task-path.md) R49.32 -- R49.34. This
> note binds nothing of its own.

> **Pointer (2026-11-22, Spec Reader round 0.5.0-21; passed the KDF Dirty
> Gate with chapter 49 §49.2.2).** For the HD shape (b), the scan that
> `scan_policy` selects, the tokens that take part in it, the entries the
> report lists and their balance members, and what the scan records are
> bound by [Chapter 49](49-withdrawal-task-path.md) R49.36; the type of
> `total_balance` by R49.35. This note binds nothing of its own.

The success HTTP status is 200.

### 35.1.D Signing policy, RPC mode, inline NFT

R35.1.4 `priv_key_policy` is an **object** tagged by `type`, with any payload in
a sibling `params` object (G for the payload key; see erratum). A bare string
(for example `"priv_key_policy": "Trezor"`) is a request-parse failure
(`InvalidRequest`). The variants are:

| `type` | `params` | Targets | Path | Effect |
| --- | --- | --- | --- | --- |
| `ContextPrivKey` (default) | none | all | one-shot and task | The daemon's own key: single-address in Iguana mode; HD derivation at the coin config `derivation_path` and `path_to_address` in HD mode. |
| `Trezor` | none | native (hardware support) | **task only** (R35.3.2) | Address and public key come from the connected device; HD shape. On the one-shot call → `UnexpectedDeviceActivationPolicy`. |
| `Metamask` | none | **WASM only** | one-shot and task | Signer is the connected MetaMask session (ch. 47); requires `rpc_mode: "Metamask"` (R35.1.4a). On a native build the value does not exist → `InvalidRequest`. |
| `WalletConnect` | `{"session_topic": "<hex string>"}` | all | one-shot and task | Signer is the external wallet of an established WalletConnect session (ch. 22, `wc_new_connection`); the address and public key are obtained from that wallet during activation; single-address shape. |

Reloaded may additionally accept `Iguana` / `IguanaPrivKey` as aliases of
`ContextPrivKey`.

> *Status note added 2026-11-17 (Reloaded-original, clean side; the cleared text
> above is unchanged; no forbidden-class input).* `IguanaPrivKey` (and its alias
> `Iguana`) is no longer an alias of `ContextPrivKey` in Reloaded. Under a
> global-HD login it activates a single-address coin on the daemon's internal key
> (the HD context's key at the node-key path), in the single-address result
> shape; `path_to_address`, `gap_limit`, `scan_policy` and `min_addresses_number`
> are then ignored. Under an iguana login it equals `ContextPrivKey`. The bare
> string spelling remains a request-parse failure, as the rule above says. The
> reference's behavior for this value under HD is not recorded here; no parity is
> claimed. See chapter 05 R46, status note of 2026-11-17.

R35.1.4a `rpc_mode` selects the JSON-RPC transport. `Default` uses `nodes`.
`Metamask` (WASM only) routes chain requests through the connected MetaMask
provider. On WASM, `rpc_mode` and `priv_key_policy` shall be **both** MetaMask
or **neither**; any other combination fails with `PlatformCoinCreationError`.
Under MetaMask: no connected session, or an active-account mismatch →
`Transport`; the provider reports the chain as not registered, or any other
provider failure while selecting the chain → `PlatformCoinCreationError`; the
provider answers with a chain id other than the coin's → `Internal`. A TRX
platform with `rpc_mode: "Metamask"` → `Internal`.

R35.1.4b `nft_req` activates the platform's NFT pseudo-coin (`NFT_<chain>`,
ch. 19) as part of the same call. Accepted forms:

- the reference-version form `{"provider": NftProvider}`, and
- the documented form, a bare `NftProvider` (G/D: the reference's table and
  example agree on the bare form, but the reference version requires the
  `provider` wrapper; both shall be accepted).

`NftProvider` is `{"type":"Moralis","info":{"url":<string URL>,"komodo_proxy":<boolean, default false>}}`
(ch. 19 §19.6.2). An unknown provider `type` or a syntactically invalid `url` is
a request-parse failure (`InvalidRequest`). Inline NFT activation performs the
same initial owned-inventory fetch as `enable_nft` for the platform's single
address and reports it in `nfts_infos`. Failures:

| Condition | `error_type` | HTTP |
| --- | --- | --- |
| Platform address is HD-derived (HD mode or hardware policy) | `UnexpectedDerivationMethod` | 500 |
| Platform ticker does not map to one of the NFT chains of ch. 19 §19.3, or the platform is TRX | `Internal` | 500 |
| Provider unreachable, non-success HTTP status, or unparseable envelope | `Transport` | 502 |
| Provider rejected the request as invalid, or an inventory entry lacks its contract type | `InvalidPayload` | 400 |
| Local storage or other internal failure | `Internal` | 500 |

An inline-NFT failure fails the whole activation (R35.1.2). In HD mode the
reference directs clients to activate NFTs with `enable_nft` after activation
instead (D).

### 35.1.E Error contract

R35.1.5 The `error_type` set, failure mapping, `error_data` shape and HTTP status
of `enable_eth_with_tokens` shall be exactly the following. All rows are
mmrpc-level for the one-shot call; for `task::enable_eth` see R35.3.5 for
placement.

| `error_type` | Failure class | `error_data` | HTTP | Basis |
| --- | --- | --- | --- | --- |
| `PlatformIsAlreadyActivated` | `ticker` already active, or lost a concurrent registration race | string: the ticker that is already active | 400 | D |
| `PlatformConfigIsNotFound` | no coins-config entry for `ticker` | string: `ticker` | 400 | D |
| `CoinProtocolParseError` | platform config `protocol` missing or unparseable (including an EVM protocol without integer `chain_id`) | object `{ticker: string, error: string}` | 500 | D |
| `UnexpectedPlatformProtocol` | platform protocol parses but is not an EVM/TRON platform protocol | object `{ticker: string, protocol: object}` -- `protocol` is the serialized coin protocol (`type`, plus `protocol_data` where the variant has it) | 400 | D |
| `TokenConfigIsNotFound` | a requested token without inline `protocol` has no config entry | string: the token ticker | 400 | D |
| `TokenProtocolParseError` | a token's config `protocol` missing or unparseable | object `{ticker: string, error: string}` | 500 | D |
| `UnexpectedTokenProtocol` | a token's protocol is not ERC-20 (TRC-20 under a TRX platform), or its `contract_address` is not a 0x-prefixed address in exact EIP-55 checksummed form | object `{ticker: string, protocol: object}` (serialized coin protocol incl. `protocol_data`) | 400 | D |
| `PlatformCoinMismatch` | a token's protocol names a platform other than `ticker` | absent | 400 | G |
| `CustomTokenError` | an inline token `protocol` was rejected (R35.2.7) | the custom-token sub-error, externally tagged (R35.2.7) | 500 | G |
| `AtLeastOneNodeRequired` | `nodes` empty or absent | string (human-readable) | 400 | G |
| `InvalidPayload` | node URL unparseable or of an unsupported scheme; swap contract absent for a trading-capable coin or zero; `swap_v2_contracts` mandatory but absent, or a member zero; fallback contract zero; coin config `derivation_path` unusable for an HD or hardware policy; `path_to_address` not derivable; inline-NFT provider rejected the request | string | 400 | G |
| `UnexpectedDeviceActivationPolicy` | `Trezor` policy on the one-shot call | absent | 400 | G |
| `WalletConnectError` | WalletConnect policy: WalletConnect context unavailable, unknown/expired session, relay failure, or the wallet declined to reveal its account | string | 400 | G |
| `PlatformCoinCreationError` | WASM MetaMask: `rpc_mode`/policy mismatch, or the provider cannot select the coin's chain | object `{ticker: string, error: string}` | 500 | D (shape from the reference's sibling platform pages) / G (mapping) |
| `UnexpectedDerivationMethod` | inline NFT or a token step required a single address but the platform is HD-derived | string (human-readable) | 500 | D (name) / G |
| `PrivKeyPolicyNotAllowed` | the selected signing policy cannot perform an operation activation needs (no such path exists in the reference version; reserved) | string | 500 | G (the method table spells it `PrivKeyNotAllowed`; the error catalogue and the reference version use `PrivKeyPolicyNotAllowed`) |
| `FailedSpawningBalanceEvents` | reserved (balance-event streaming could not be started) | string | 400 | G |
| `Transport` | the EVM nodes (or the MetaMask provider, or the inline-NFT provider) gave no usable answer -- R35.1.6 | string (human-readable) | 502 | D |
| `Internal` | hardware-policy failures (R35.3.2); HD wallet storage failure; inline-NFT chain unsupported; MetaMask chain-id mismatch; any other unexpected failure | string (human-readable) | 500 | D (name/shape) / G (mapping) |
| `NoSuchTask` | task variant only, framework-originated | integer: task id | 400 | G |
| `TaskTimedOut` | task variant only, framework-originated timeout | object `{duration: {secs: integer, nanos: integer}}` | 500 | G |

The reference's Error Types table lists `InternalError`; the discriminant on the
wire is `Internal` (G: the catalogue and the reference version agree on
`Internal`).

R35.1.6 **Backend failure mapping (binding).** For every point at which
activation needs an answer from a backend, the outcome shall be:

| Failure point | Condition | `error_type` | `error_data` | HTTP | Basis |
| --- | --- | --- | --- | --- | --- |
| Any node-reachability probe the implementation performs before use | no node answers | `Transport` | string | 502 | D |
| Chain-height read (phase 7) | no node returns a usable answer (connection failure, timeout, HTTP non-success status such as 502, JSON-RPC error, unparseable response) | `Transport` | string | 502 | D |
| On-chain token `decimals()` read (phase 5) | as above | `Transport` | string | 502 | G |
| Platform or token balance read, single-address or HD (phase 7) | as above | `Transport` | string | 502 | G |
| Inline-NFT inventory fetch (phase 6) | provider unreachable / non-success / unparseable | `Transport` | string | 502 | G |
| MetaMask provider (WASM) | no session / account mismatch / provider error on a chain request | `Transport` | string | 502 | G |
| WalletConnect relay or wallet | session/relay failure | `WalletConnectError` | string | 400 | G |
| Some, not all, nodes unresponsive | at least one node answers each request | success | -- | 200 | G |

The mandatory case -- **every supplied node unresponsive** (for example every
node answering HTTP 502) -- shall produce `Transport` with a **string**
`error_data` and HTTP 502, regardless of which phase first touches the network.
The reference's example for this case carries the message "Failed to get client
version for all nodes" (public-docs citation; the message text is not bound).

> **Upstream divergence (informative).** In the reference version
> `v3.0.0-beta` no reachability probe happens before use, and a chain-height
> read that gets no usable answer is reported as `Internal` (HTTP 500); with
> every node down and all token decimals present in config, that is the first
> network failure, so the reference version answers `Internal` where the public
> reference documents `Transport`. The public reference is explicit for this
> case and governs. In `v2.6.0-beta` an on-chain decimals read that gets no
> usable answer is reported as `Internal`; `v3.0.0-beta` reports it as
> `Transport`, which this chapter binds.

> **Upstream divergence (informative).** `v2.6.0-beta` treats
> `swap_contract_address` as mandatory at request-parse level for every coin (an
> absent value is `InvalidRequest`, a zero value `InvalidPayload`);
> `v3.0.0-beta` accepts its absence for a wallet-only coin and reports its
> absence for a trading-capable coin as `InvalidPayload`. This chapter binds the
> `v3.0.0-beta` behaviour; both answer HTTP 400 for a trading-capable coin.

> **Public-docs erratum (informative).** The public reference (a) names the
> proxy flag `komodo_auth` in its CoinNode table while every example uses
> `komodo_proxy`; (b) shows `ws_url`, which is not consumed; (c) links
> `swap_v2_contracts` to a table copied from TokensRequest -- the real members are
> those of its example; (d) documents `nfts_infos` as a "list" although every
> example (and the reference version) returns an object map; (e) shows the
> WalletConnect policy as `{"type":"WalletConnect","data":"<topic>"}` and types
> `data` as a list -- the reference version requires
> `{"type":"WalletConnect","params":{"session_topic":"<topic>"}}`, which this
> chapter binds (when EVM WalletConnect signing is implemented, the docs form
> shall be accepted alongside it, as ch. 36 R36.1.3 does for Tendermint by
> maintainer decision); (f) spells `PrivKeyNotAllowed` and `InternalError` in the method
> table; (g) states a default of `3` for `required_confirmations`; the reference
> version uses the coin config, else 1. By maintainer decision (2026-10-11) this
> chapter binds the coin config, else 3 -- the rule the docs' own BCH page
> states -- so a coin without a configured value waits for 3 confirmations, the
> safer of the two documented numbers; (h) marks
> `swap_contract_address` and `fallback_swap_contract` as required while the
> reference version accepts their absence as described in R35.1.1 -- accepting
> their absence is a superset that cannot break a client that sends them; (i) shows the
> bare `NftProvider` for `nft_req` while the reference version requires the
> `provider` wrapper -- both are accepted (R35.1.4b); (j) documents the
> HD-only `chain` as an integer while its examples use strings.

> **Upstream divergence (informative).** The reference version does not parse
> `tx_history`, `requires_notarization` or the gas-station fields of this method
> (no background history for an EVM platform activated this way, no gas-station
> pricing); this chapter keeps their documented effect (R35.1.1a), which changes
> no wire shape.

> **Reloaded status (informative).** Implemented on `fix/activation-api-parity`:
> the full request table, the R35.1.2 precedence including the three-pass token
> batch, both result shapes with `nfts_infos` and `get_balances`, the HD address
> at the coin's `derivation_path` plus `path_to_address` (Reloaded previously
> bound the daemon's internal identity key; see the upgrade note in
> `CHANGELOG.md`), the `04`-prefixed `pubkey`, the R35.1.5 error table and the
> R35.1.6 backend-failure mapping (every node unresponsive is `Transport`,
> string, 502). Remaining deviations:
> 1. The `WalletConnect` policy parses but answers `WalletConnectError` (400):
>    WalletConnect signing for EVM coins is not available in this build.
> 2. `ws://` / `wss://` node URLs are rejected as `InvalidPayload`, because the
>    node transport is HTTP-only.
> 3. `komodo_proxy` is parsed but requests are not proxy-signed.
> 4. `contract_supports_watchers` is parsed only.
> 5. Under MetaMask (WASM) chain requests still go to `nodes`, not through the
>    provider.

*Status note (2026-11-17), TRON platform (PR #405).* The `ticker` row's TRON
platform protocol is now accepted on this route (`TRX` platform, `TRC20` tokens
in `erc20_tokens_requests`; behind `TRON_ACTIVATION_AVAILABLE`, `false`, so the
route answers the "not available" refusal for now). For a TRON platform the
`nodes` list is HTTP(S) only; `komodo_proxy` is parsed and, as for item 3 above,
does not sign requests; each entry also reads the optional `headers` object of
chapter 21 R-N9 (the `tron_api_key` applies to its URL as well); and the
swap-contract members take the base58check and hex forms of chapter 21 R21.B2
besides the EVM `0x` form. Chapter 21 §21.4 and R21.10B.2 govern the rest.

*Status note (2026-11-20), TRON switched on.* `TRON_ACTIVATION_AVAILABLE` is
`true` and the "not available" refusal is gone: this route activates a `TRX`
platform and its `TRC20` tokens. A TRON coin is wallet-only while
`TRON_SWAPS_AVAILABLE` is `false` (chapter 21 D6, R21.B3).

*Status note (2026-12-20), TRON swaps on (pointer).* `TRON_SWAPS_AVAILABLE`
is `true` from this date. A TRON coin whose coins-config entry does not say
`wallet_only` can trade, and this route requires `swap_contract_address`
for it, as for an EVM coin that can trade. `swap_v2_contracts` is never
required for a TRON platform. Chapter 21, the status notes of 2026-12-20
at R21.B2 and R21.B3, govern.

---

### 35.1.F Multi-node access contract

> **Clearance (chapter 01 T1, R40).** This section and the material that
> cites it (the T35.24 -- T35.33 items of §35.8A, D35.8, the acceptance
> criterion of §35.8 that names §35.1.F, and the cross-reference sentences
> added to chapters 17, 21 and 57 on the same day) were authored by the KDF
> Spec Reader on 2026-10-26 from the reference rows `v2.6.0-beta` and
> `v3.0.0-beta` (chapter 02 §2.15A). **They passed the KDF Dirty Gate on
> 2026-10-26** before clean-side implementation; nothing needed scrubbing.
>
> - *Extent.* The EVM coin layer's multi-node access subsystem at both rows:
>   the HTTP and WebSocket node transports, the per-request rotation layer,
>   node setup in both activation routes (v2 `nodes`, legacy `urls`), the
>   ERC-20 token-metadata reads, the signed-transaction send path with its
>   nonce gathering and nonce-increase wait, and the RPC error
>   classification. Quantity: seven source files per row, fourteen file
>   states in total, plus the difference between the two rows; every
>   candidate hunk in the four chapters was read in full. Both rows were
>   confirmed to exist, and every fact bound in R35.1.7 -- R35.1.13 was
>   confirmed to hold at both.
> - *Method.* By reading the reference and the candidate, combined with a
>   mechanical pattern scan of the candidate diff for commit identifiers,
>   pull-request numbers, corpus path fragments, source-file suffixes and
>   private-identifier candidates drawn from the reading.
>   `tools/clean_room_gate.py` was not used: the candidate embeds no fenced
>   code block.
> - *Measure.* 0.02 for this chapter and 0.00 for each of the chapter 17,
>   21 and 57 sentences, all below the 0.10 threshold. No quoted or
>   near-verbatim reference text, no non-wire-visible identifier, no
>   control-flow transcription and no reference string literal was found;
>   the R35.1.15 message form is Reloaded-original.

This section binds how the EVM coin layer uses the `nodes` list of R35.1.1
(and the `urls` list of the legacy `enable` route, ch. 55 §55.4) **after**
activation has accepted it: which node a JSON-RPC request goes to, when the
next node is tried, what the caller sees when every node fails, how long a
node may hold a request, and what a log line or error text may say about a
node. It applies to every request the coin layer issues on behalf of the
platform coin, its ERC-20 tokens and its NFT pseudo-coin under
`rpc_mode: "Default"`, over both the HTTP and the WebSocket transport; the
MetaMask provider path (R35.1.4a) has a single provider and is outside it.
Reloaded's node transport is HTTP-only and rejects `ws://` / `wss://` node
URLs at activation (deviation 2 in the note closing §35.1.E), so the
WebSocket parts of the rules below bind Reloaded only if a WebSocket
transport is added.
The two reference rows agree on every rule below unless a rule says
otherwise; the Reloaded-only rules R35.1.14 -- R35.1.17 are marked as such.
The labels (a) -- (e) used below are the five questions settled by the
2026-10-26 pass: (a) batch responses, (b) execution errors, (c) the scope of
stickiness, (d) the scope of the cutoff, (e) re-sending a signed transaction.

R35.1.7 **Node order at activation (G, both rows).** The configured node list
shall be put into a uniformly random order **once**, when the coin is built,
and that order shall be the starting order of R35.1.9. The order is held only
in the running coin instance: it is not persisted, and a re-activation of the
same coin draws a fresh order. A token activated against the platform
(`erc20_tokens_requests`, `enable_erc20`, `task::enable_erc20`) starts from a
copy of the platform's list in the platform's then-current order; afterwards
the token's order evolves on its own under R35.1.9. *Reloaded divergence
(D35.8 (i)):* a Reloaded token **shares** the platform's live order instead,
so a node the platform has demoted is demoted for its tokens too; this is
observable only in which node receives a token's requests.

R35.1.8 **Per-request failover (G, both rows).** For every request other than
the signed-transaction broadcast of R35.1.12, the nodes shall be tried one at
a time in the current order, and the request ends with the answer of the
**first** node that returns a decodable, successful JSON-RPC result. Each of
the following outcomes is a **node failure** and advances the request to the
next node:

- the connection cannot be made, or the transport fails while sending or
  receiving;
- the per-node cutoff of R35.1.10 elapses;
- the HTTP status is not a success (2xx) status;
- the body is not a decodable JSON-RPC response, **or** decodes to a batch
  envelope where a single response was requested (item (a) of the 2026-10-26
  question list: the reference never issues batch requests, so a batch
  response is simply an undecodable answer; per-element semantics of a batch
  are therefore a *Reloaded choice* if batching is ever introduced, with the
  constraint that an undecodable batch envelope fails the node as a whole);
- a success (2xx) status whose body carries a JSON-RPC **error object** --
  for any method and any error code. This includes an execution revert or a
  gas-estimation failure (`eth_call`, `eth_estimateGas`; codes `3` and
  `-32000`) and a transaction-pool rejection (`eth_sendRawTransaction`
  through the per-request path, R35.1.12 last paragraph). No request kind is
  exempt, and there is no "deterministic rejection, stop here" short-circuit
  on this path (item (b), first half).

A request whose first node answers is not retried anywhere else; a subset of
failing nodes is not an error (R35.1.2 last paragraph).

*(Added 2026-11-08.)* *Reloaded divergence (D35.11):* a node whose cutoff
elapses is still listened to after the request has moved on; see the note
after R35.1.10.

*(Added 2026-11-02.)* The hostname of a node URL is resolved through the
node's resolver (chapter 45 §45.6B). A failed lookup is a node failure of the
first kind above.

R35.1.9 **Sticky last-good node (G, both rows).** When a node answers, the
list shall be **rotated** so that the answering node becomes first: the nodes
that failed before it in this request move to the tail in their previous
relative order, and the nodes after it keep their relative order behind it.
The resulting order is the starting order of the next request on the same
coin instance, is shared by every caller of that instance, and lives only as
long as the instance (item (c); see R35.1.7 for tokens and re-activation).

R35.1.10 **Per-node cutoff; no overall deadline (G, both rows).** Each node
attempt shall be bounded by a **10-second** wall-clock cutoff that covers the
whole attempt -- connection, request, reading the complete body and decoding
it. A lower-layer per-request timeout may exist but shall not be longer than
needed to be subsumed by the cutoff (the reference's lower layer uses 30 s,
which the 10 s cutoff always pre-empts). There is **no** overall deadline
beyond the sum of the per-node cutoffs: a request over *N* nodes may take up
to about *N* × 10 s before R35.1.11 applies (item (d)).

> **Informative (both rows).** The reference lets only one rotation run at a
> time per coin instance: a second request on the same instance waits until
> the first has finished its walk through the list. Whether to serialize is a
> *Reloaded choice*; whichever is chosen, the order of R35.1.9 must remain
> well defined under concurrent requests. *Reloaded divergence (D35.8 (iii)):*
> requests on one coin instance run **concurrently**. Each request walks a
> snapshot of the order and, when a node answers, stores the rotation of that
> snapshot, the last store winning; the stored order is therefore always a
> complete permutation of the nodes, and a node reaches the front only by
> answering. No lock guarding the order is held while a node is being asked.

> **Reloaded divergence (D35.11, maintainer decision 2026-11-08): a node that
> hits the cutoff is kept listening.** In Reloaded the 10-second cutoff is the
> point at which the request *moves on* to the next node, as R35.1.8 says; it
> is not the point at which the exchange is given up. The exchange of a node
> that has not answered by then keeps running until **30 seconds from its own
> start** (the lower-layer bound named in R35.1.10), and the request keeps it.
> While the request waits for the node it asked last, and after it has asked
> the last node, the first decodable, successful answer from **any** node it
> has already asked ends the request. That node is the answering node of
> R35.1.9: the nodes before it in the walk move to the tail in their previous
> relative order, the nodes after it keep their order behind it, stored with
> the last-store-wins rule of the Informative note above. After the last node
> the request waits for the exchanges that are left, until each has answered,
> failed or reached its 30-second bound. **Nothing is sent twice:** no node is
> asked again and no new request is created; the request only stops throwing
> away an answer it has already asked for, so the load on a rate-limited host
> does not grow. The all-failed error of R35.1.11 keeps its form, with each
> node counted by its final outcome: a failure a kept exchange returns late is
> that node's failure, a kept exchange that reaches its bound counts as a
> cutoff, the nodes are taken in the order they were asked, and a request on
> which every node ran out keeps the "nodes unreachable" text. The worst case
> of a request over *N* nodes becomes about (*N* − 1) × 10 s + 30 s instead of
> *N* × 10 s (two nodes: 40 s instead of 20 s). A transport that talks to one
> node, with or without failover (R35.1.12 steps 1 and 2 and a one-node
> `nodes` list), has no later node to move on to and is unchanged: its
> exchange ends at its own bound. The change is not peer-visible: it changes
> only which RPC node's answer is used and how long a request may take, so it
> carries no switch. D35.11 records the decision and the options not taken.

R35.1.11 **All nodes failed (G, both rows).** When every node fails the caller
shall receive a single error that is:

- the failure of the **last node whose failure was not a cutoff** -- a
  transport failure, a non-2xx status, an undecodable body, or a JSON-RPC
  error object -- even when a later node failed by cutoff; or
- a generic "nodes unreachable" transport-class error when **every** node
  failed by cutoff.

A JSON-RPC error object that reaches the caller this way is the responding
node's error as the node sent it (code, message and any data), rendered by
the RPC client layer and carrying **no** node URL (the reference's JSON-RPC
error texts never name the node); the coin layer classes it as an
invalid-response failure, not a transport failure. So when every node answers
an `eth_call` with the same revert, the caller sees the **last** node's revert
code and message (item (b), second half). Transport-class failures (connection,
non-2xx, undecodable, cutoff) class as `Transport` for the activation rows of
R35.1.6 and ch. 55 §55.3; how each RPC maps the two classes onto its
`error_type` set is bound by that RPC's chapter.

> **Reloaded divergence (coin-layer class, maintainer decision 2026-10-26).**
> Reloaded keeps the two classes apart up to its RPC client layer -- a
> JSON-RPC error object reaches the caller as the client's error-response
> kind, a transport-class failure as its transport kind -- but its EVM coin
> layer then reports both as a transport failure, as it did before this
> section. The coin-layer distinction is not made because a wait loop of the
> swap path retries a read only on a transport failure and returns at once on
> any other, so classing a node's JSON-RPC error differently would turn a
> retried read into an immediate failure. No RPC's `error_type`, `error_data`
> shape or HTTP status differs: the `withdraw`, trade-preimage and balance
> error mappings already report an invalid-response failure as `Transport`.

R35.1.12 **Signed-transaction broadcast (G, both rows).** A transaction the
coin signs itself (swap payments, spends, refunds, approvals, `withdraw`) is
**not** broadcast through R35.1.8. Instead:

1. **Nonce.** The pending nonce of the sending address
   (`eth_getTransactionCount` with the `pending` block tag) is requested from
   **every** node concurrently. Node failures are logged, not returned. If no
   node answers, the round is repeated after one second, up to five more
   times, before the send fails. The highest nonce wins, and the set of nodes
   that reported it is remembered. *Reloaded (informative):* each node is
   asked over its own single-node connection bounded at 30 s, the bound of
   step 2, not the R35.1.10 cutoff; the rule above binds no per-node bound for
   this step.
2. **Send.** `eth_sendRawTransaction` is sent **concurrently to every node of
   that set**, each with the lower-layer per-request timeout (30 s in the
   reference) and without the R35.1.10 cutoff or the R35.1.9 rotation. The
   broadcast succeeds as soon as **one** of them accepts; it fails only when
   all of them fail, with the last failure's text. There is no re-send to a
   further node after an acceptance, so a node that answers "already known",
   "nonce too low" or "replacement underpriced" because a sibling node took
   the transaction first does not fail the broadcast (item (e), first half).
3. **Wait.** After acceptance the sender polls step 1 every second until the
   reported pending nonce exceeds the one it used; this wait has no bound in
   the reference (a `Code-quality finding` is recorded below).

> **As built (Reloaded; 2026-11-07; updated 2026-11-08).** The log level and the
> wording of a failing node's line in step 1 are decided after the round, from
> whether a node answered and, if none did, from the number of the round. The
> failures of a round are collected during the round and logged after it. There
> are three forms, each in the R35.1.16 form (ticker, host, "(node *i* of *n*)")
> and each, for a node that cannot be named, without the node part:
>
> - another node answered in the round: a **warn** line, `[<ticker>] Nonce
>   request for addr <address> failed (<failure>) on node <host> (node <i> of
>   <n>); another node answered`, which does not read as an error, whatever the
>   round;
> - no node answered and the round will be repeated (it is one of the first
>   five of the six rounds): a **warn** line, `[<ticker>] Nonce request for addr
>   <address> failed (<failure>) on node <host> (node <i> of <n>); no node
>   answered, retrying (round <k> of 6)`, because a later round can still
>   succeed and the send then goes through;
> - no node answered in the last round, so the request fails: an **error**
>   line, `[<ticker>] Error <failure> when getting nonce for addr <address> from
>   node <host> (node <i> of <n>)`.
>
> The retries, the number of rounds, the pause between them and the choice of
> the nonce do not change. A log line is not peer-visible, so nothing here is
> bound against the reference.

> **Status note (2026-12-11, Reloaded-original, clean side; maintainer
> decisions of 2026-12-11 and 2026-12-12).** Three additions to step 2. No
> existing sentence is changed. The outcome of step 2 stays as written: the
> broadcast succeeds with the first acceptance and fails, with the last
> failure's text, when no asked node accepts.
>
> 1. *A line for every node that failed.* Each node whose send failed before
>    the broadcast ended gets one log line in the R35.1.16 form: `[<ticker>]
>    Broadcast of transaction <hash> failed (<failure>) on node <host> (node
>    <i> of <n>)`, followed by `; another node took the transaction` when
>    one did. `<failure>` is `error <code>: <message>` for a JSON-RPC error
>    and the transport's own text for a request without an answer within its
>    bound or a failure of the connection. The line is written at **warn**.
>    It is written at **debug** when another node took the transaction and
>    this node answered that it already has it. For the request of step 2
>    the warn line of R35.1.15 is written at debug, so one failure is not
>    warned about twice. A node that cannot be named gets the line without
>    the node part.
> 2. *The kind of a failed broadcast.* The error of a broadcast that no
>    asked node accepted carries, besides its text and the signed
>    transaction, one of three kinds:
>    - every asked node answered a JSON-RPC error that refuses the
>      transaction ("refused by every asked node");
>    - an asked node answered that it already has the transaction;
>    - otherwise: not every asked node answered.
>
>    A JSON-RPC error is read in this order. It says that the node already
>    has the transaction when its message contains, in any letter case,
>    "already known", "alreadyknown", "known transaction" (not as part of
>    "unknown transaction"), "already imported" or "already exists". It
>    says nothing about the transaction when its code is -32603 (internal
>    error), -32005 (limit exceeded) or 429, or when its message contains,
>    in any letter case, "rate limit", "rate-limit", "ratelimit", "too many
>    requests", "throttl" or "quota". Every other JSON-RPC error refuses
>    the transaction. A node whose error says nothing about the
>    transaction counts as a node that did not answer, as a node without
>    an answer within the bound and a node with an HTTP status outside 2xx
>    do. A client can use -32005 for a refusal of the transaction itself:
>    Besu answers it for a transaction whose gas limit is above the
>    block's. Such an answer still counts as saying nothing about the
>    transaction, and the transaction is then broadcast again within the
>    bound of item 3. The kind is typed; no caller reads it from the text.
> 3. *A second broadcast of the same bytes.* While a swap waits after a
>    failed send of its payment (chapter 51, status note of 2026-12-11 after
>    R29), the coin sends the same signed bytes again when the swap asks for
>    it. Nothing is signed and step 1 is not repeated. The bytes go
>    concurrently to **every** node of the coin's list, not only to the set
>    of step 1, each with the per-request bound of step 2. The answer is
>    *held* as soon as one node accepts the transaction or answers that it
>    already has it, *refused* when every node answered a JSON-RPC error
>    that refuses the transaction (item 2), and *open* otherwise. On
>    *held* the nonce is recorded as the
>    nonce of an accepted broadcast (R35.1.12A item 1). The per-node lines
>    of item 1 are written at debug for this broadcast. Only the payment
>    call of the swap is sent again; a token approval is not.
>
> The lines are local log lines and no wire shape changes. The reference's
> behavior on these three points was not checked, so nothing here is bound
> against it.

> **Status note (2026-12-12, Reloaded-original, clean side; maintainer
> decision of 2026-12-12).** One addition after step 2: the look after an
> accepted send. No existing sentence is changed. Steps 1 to 3, the result
> of the send, its errors and its timing stay as written.
>
> Step 2 ends at the first acceptance, so the transaction can rest with one
> node. After a broadcast of step 2 that a node accepted, the coin asks
> whether its nodes return the transaction and sends the same signed bytes
> again while too few of them do.
>
> 1. *Which sends.* Every send that goes through steps 1 to 3 (swap sends of
>    both protocol versions, the taker fee, a token approval), on a coin
>    whose node list holds nodes of at least two distinct hosts and that is
>    not of the TRON family. Hosts are told apart as chapter 51 R100 item 7
>    tells them apart. A coin with one node, or with nodes of one host, has
>    no look and makes no request for one. A caller-supplied raw
>    transaction has no look.
> 2. *Beside the send.* The look is a task of the coin instance, started at
>    the acceptance. The send does not wait for it. The look holds no nonce
>    lock and changes neither the record of accepted nonces (R35.1.12A item
>    1) nor anything the send returns. It is work of the instance that is
>    registered under the coin's ticker: a send of an instance that is not
>    registered has no look. The look ends when that instance is removed,
>    and it makes no further request once the node is stopping. A look that
>    ended leaves nothing with the instance.
> 3. *An ask.* Every node of the coin is asked at the same time, each on
>    its own, for the transaction by its hash. The ask counts the hosts
>    whose nodes return it.
>    - A node returns it with a block: the look ends.
>    - Nodes of two or more hosts return it: the look ends.
>    - Otherwise, also when a read failed: the same signed bytes are
>      broadcast again to every node of the coin, as item 3 of the status
>      note of 2026-12-11 above sends them (nothing is signed, step 1 is
>      not repeated). When every node refuses the bytes, the look ends.
>      Otherwise it goes on to the next ask, if there is one.
> 4. *Pace and bound.* Three asks: 15, 45 and 105 seconds after the
>    acceptance. After the third ask and its broadcast the look ends.
> 5. *Lines.* They name the coin and the transaction hash and no node:
>    - at **info**, once per look, at its first broadcast: `[<ticker>]
>      transaction <hash>: nodes of <k> of <h> hosts return it <secs> s
>      after a node accepted it; it is broadcast again to every node`;
>    - at **warn**, once, when the look ends after the third ask without
>      two hosts and without a block: `[<ticker>] transaction <hash>: nodes
>      of <k> of <h> hosts return it <secs> s after a node accepted it; it
>      was broadcast again <m> times and is not followed further here`. A
>      look that ends because every node refused the bytes, at the third
>      ask too, has no such line;
>    - at **debug**: each ask and every other end of a look. The per-node
>      lines of the broadcast inside a look are written at debug.
>
>    `<secs>` is the measured time of the ask since the acceptance, in
>    whole seconds. The line a directed read writes for a node's own
>    failure (R35.1.15) is not a line of the look and is written as for any
>    other directed read.
>
> The look writes no swap event and stores nothing; no wire shape changes.
> What a swap does with its transaction afterwards is the swap's own rule
> (chapter 51). The reference's behavior on this point was not checked, so
> nothing here is bound against it.

> **Status note (2026-12-13, Reloaded-original, clean side; maintainer
> decisions of 2026-12-12).** Two additions for a transaction whose send
> ended with an error that kept the signed bytes: a read of that
> transaction, and the second broadcast of item 3 of the status note of
> 2026-12-11 above for more than the payment call. A swap uses both for
> its fee, its claims and its refunds (chapter 51 §51.6M). No existing
> sentence is changed. A coin of the TRON family has neither.
>
> 1. *The read of a kept transaction.* The coin has this read for a signed
>    transaction that the coin's own address signed. It answers one of:
>    - *a node returns it, and it is not mined*: a node returns the
>      transaction by its hash and has no receipt of it;
>    - *mined and succeeded*, or *mined and failed*, by the status of its
>      receipt;
>    - *its nonce is used*: no node returns the transaction and the
>      signer's transaction count is above the transaction's nonce. Every
>      node of the coin is then asked for the transaction once more, each
>      on its own; when one returns it, the answer is undetermined
>      instead;
>    - *not taken*: no node returns the transaction and the signer's
>      transaction count is not above its nonce, so it can still be mined;
>    - *undetermined*: a read failed, or the nodes do not agree.
>
>    The node requests are those of the payment's read after a failed send
>    (chapter 51, status note of 2026-11-28 after R29): the transaction by
>    its hash, then its receipt, or the signer's transaction count when the
>    node does not return the transaction. Where the coin has agreed swap
>    reads (chapter 51 R100), each node is read at its own latest block and
>    two hosts must give the same answer; an answer in which a node returns
>    the transaction, not mined or mined and succeeded, is taken from one
>    node. Elsewhere the
>    requests go once through the node failover. Unlike the payment's read,
>    this read does not ask the swap contract for a state: it answers for
>    the transaction only.
> 2. *The second broadcast.* Item 3 of the status note of 2026-12-11 above
>    holds for every transaction that has the read of item 1, with the same
>    three answers and the same record of the nonce on *held*. The last
>    sentence of that item stays true for the wait it names, the one after
>    a failed send of a swap's payment.
>
> Both are local to the node: no wire shape changes and nothing is signed.
> The reference's behavior on these points was not checked, so nothing here
> is bound against it.

> **Status note (2026-12-14, Reloaded-original, clean side; maintainer
> decision of 2026-12-14).** *The look for a kept transaction that a node
> holds.* One addition to the status notes of 2026-12-12 and 2026-12-13
> above. No existing sentence is changed.
>
> A send that ended with an error starts no look, since no node accepted
> it. When the coin then finds that a node holds the kept transaction, the
> transaction can rest with that one node, as after an acceptance at step
> 2. The coin then starts the look of the status note of 2026-12-12 for it.
>
> 1. *When the look starts.* For a kept transaction of the coin's own
>    address, on a coin that has a look (item 1 of the status note of
>    2026-12-12), at each of:
>    - a second broadcast of the kept transaction (item 3 of the status
>      note of 2026-12-11 and item 2 of the status note of 2026-12-13) that
>      answers *held*: a node took the transaction, or answered that it
>      already has it;
>    - a read of the kept transaction (item 1 of the status note of
>      2026-12-13) that answers that a node returns it and it is not mined.
>
>    A read that answers *mined and succeeded* starts no look, and neither
>    does any other answer.
> 2. *Once per transaction.* The coin instance keeps the hashes of the
>    kept transactions for which it started a look, at most 1,024 of them
>    with the oldest dropped first, for its session. A transaction whose
>    hash is kept starts no second look, whichever of the two events of
>    item 1 comes again. A token keeps its own hashes.
> 3. *The look* is the one of the status note of 2026-12-12, items 2 to 5,
>    with the same asks, ends and log lines. Its times count from the
>    moment the look is started, which stands for the acceptance in those
>    items and in its lines.
> 4. *What does not change.* The answer of the second broadcast and of the
>    read, the record of the nonce, and every step of a swap that uses them
>    (chapter 51 §51.6M) are as before: none of them waits for the look or
>    depends on how it ends. A send that a node accepted starts its look at
>    step 2 as before and is not counted in item 2.
>
> Known limit: a coin instance that is not the registered instance of its
> ticker makes no look (item 2 of the status note of 2026-12-12) and keeps
> the hash all the same.
>
> Local to the node: no wire shape changes and nothing is signed. The
> reference's behavior on this point was not checked, so nothing here is
> bound against it.
>
> T35.42 *The look for a kept transaction that a node holds.* With scripted
> nodes of two hosts: a second broadcast of a kept transaction that a node
> takes starts one look, which asks the nodes for the transaction and sends
> the same bytes again while nodes of fewer than two hosts return it; a
> second broadcast that a node answers with "already known" starts it too; a
> read that shows the transaction returned by a node and not mined starts
> it; a read that shows it mined, a refused or open second broadcast and an
> undetermined read start none; a second event for the same transaction
> starts no second look; the memory keeps at most 1,024 hashes; a coin
> whose nodes are of one host starts none; the answers of the second
> broadcast and of the read are the same with and without a look.

> **Status note (2026-12-14, Reloaded-original, clean side; maintainer
> order of 2026-12-12).** Inside a recovery attempt of a legacy swap, the
> send of this rule hands the attempt the signed transaction before step 2
> and the outcome of step 2 afterwards, and a recorded transaction of such
> an attempt can be broadcast again to every node of the coin (chapter 51
> §51.6J, status note of 2026-12-14). Outside such an attempt nothing
> changes, and no sentence above is changed. A coin of the TRON family is
> not covered.
>
> *Addition of 2026-12-14.* That second broadcast of a recorded transaction
> starts the look of the status note above (the look for a kept transaction
> that a node holds), as the second broadcast and the read of its item 1
> do: when a node takes the transaction or answers that it already has it,
> and when every node refuses it and the read answers that a node returns
> it and it is not mined. Items 2 to 4 of that note hold for it. Test row:
> chapter 51 T69 item 7.

> **Status note (2026-12-16, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15).** *The look at the nonce before a second
> broadcast.* One addition to the second broadcast of item 3 of the status
> note of 2026-12-11, of item 2 of the status note of 2026-12-13 and of a
> recorded transaction (the status note above). No existing sentence is
> changed; where one of them says that the bytes go to every node, this
> note says when they do not.
>
> Below, K is the signed transaction that is to be broadcast again, and N
> is its nonce. By the time of the second broadcast another transaction of
> the address can have N. Nodes that do not know that one would take K,
> and only one of the two can be mined.
>
> 1. *When.* Before every second broadcast that a swap or a recovery asks
>    for. The look after a send and the look for a kept transaction (the
>    status notes of 2026-12-12 and 2026-12-14) broadcast as before.
> 2. *Under the lock.* The coin takes the lock that orders the sends of
>    the address (the status note of 2026-12-14 after T35.41, item 3) and
>    holds it until the nonce of an accepted K is recorded. It waits for
>    the lock 30 seconds at most. Past that, or when the node is stopping,
>    nothing is broadcast, and the answer is *not made*.
> 3. *The look.*
>    - The pending nonce is read once from the nodes that a send reads it
>      from (R35.1.12 step 1 with the status note of 2026-12-14 after
>      T35.41). A read longer than 30 seconds counts as no answer.
>    - When the record of the last accepted broadcast of the address
>      (R35.1.12A item 1) holds N or a later nonce under another hash, the
>      answers decide by item 4, second list.
>    - Otherwise every node is asked for K. When a node returns it, K is
>      broadcast to every node, as before.
>    - Otherwise the answers decide by item 4, first list.
> 4. *The decision.* A voice is one host (chapter 51 R100 item 7); for a
>    coin with a trusted node each of its trusted entries is one, as in the
>    status note of 2026-12-14 after T35.41. Voices are counted in total
>    over the configured nodes of the read, also those that did not answer.
>
>    Without such a record:
>    - *taken*: two voices report a nonce above N; or there is one voice in
>      total and it does; or, for trusted entries, one is above N and none
>      is at or below it;
>    - *free*: no answer is above N and at least one node answered. For a
>      fee or a payment two voices must be at or below N, where there are
>      two or more in total;
>    - *undecided*: every other case, no answer included.
>
>    With such a record:
>    - *taken*, when it holds exactly N and a node returns its transaction;
>    - *free*, when two voices are at or below N, or one when there is one
>      in total;
>    - otherwise *taken* for a claim or a refund, and *undecided* for a fee
>      or a payment.
> 5. *What follows.* Free: K goes to every node. Taken: nothing is
>    broadcast, and the answer is *nonce taken*. Undecided: a fee or a
>    payment is not broadcast, and the answer is *not made*. An undecided
>    claim or refund goes to every node except those that reported a nonce
>    above N, because the swap contract lets a payment be claimed or
>    refunded once only; when no node is left, the answer is *not made*.
> 6. *The answers.* A broadcast that was made answers held, refused or open
>    as before. *Nonce taken* and *not made* are two further answers; after
>    either of them no node was asked to take K. What a swap does with them
>    is in chapter 51 (the status note of 2026-12-16 at the end of §51.6M,
>    and the one in §51.6J).
> 7. *Line.* An undecided claim or refund that is broadcast gives one
>    warning per transaction: the coin, the hash of K, N, and that the
>    nodes do not agree whether the nonce is free. It names no node.
>
> Known limit: a fee or a payment needs two hosts that agree. While one of
> two hosts does not answer, it is not broadcast again, and the swap goes
> on asking within its bound.
>
> Local to the node: no wire shape changes and nothing is signed. The
> reference's behavior on this point was not checked, so nothing here is
> bound against it.
>
> T35.49 *The look at the nonce before a second broadcast.* With scripted
> nodes, for a fee, a payment, and a claim or refund: the decision for
> every mix of answers at, below and above N and of silent nodes, over one,
> two and three hosts and over one and two trusted entries, without a record
> and with each kind of record; a free nonce sends K to every node; two
> hosts above N stop it; one of three hosts above N stops a fee and a
> payment, and a claim goes to the other two only; no answer stops a fee
> and a payment and not a claim; a node that returns K leads to the
> broadcast although its nonce is used; a recorded transaction of N that a
> node returns stops it, also when another node returns K; a send that
> holds the lock and takes N while the second broadcast waits stops it; a
> lock that is not free in time, and a node that is stopping, answer *not
> made*; after a held second broadcast the next send takes N + 1; the
> warning is written once and names no node.

A caller-supplied raw transaction submitted through the `send_raw_transaction`
RPC is **not** a signed-by-the-coin send: it is broadcast through R35.1.8, so a
JSON-RPC rejection from the first node leads to a submission to the next node,
and when every node rejects it the caller sees the last node's rejection
(item (e), second half).

> **Code-quality finding (informative; source: the reference, both rows).**
> The nonce-increase wait of step 3 loops without an upper bound while the
> nodes keep failing or keep reporting the old nonce; a transaction dropped by
> every pool after acceptance stalls the sending step forever. Proposed fix:
> bound the wait (for example by the coin's swap-transaction confirmation
> budget) and surface a distinct timeout failure so the swap state machine can
> act. Reloaded's own send path has the same shape and is covered by the same
> proposal.

R35.1.12A **A stale pending nonce (Reloaded-original; maintainer decision of
2026-12-05; not corpus-sourced).**
Steps 1 to 3 of R35.1.12 rest on the nodes that answer. They allow this
sequence: the coin sends a transaction with nonce *n*; its next send asks the
nodes again; the nodes that answer have not yet seen the first transaction and
report *n*; the second transaction is signed with *n* and sent to exactly
those nodes, which accept it; the wait of step 3 ends at once, because some
node reports a pending nonce above *n* on account of the first transaction.
When the first transaction is mined the second one can no longer be mined, and
the send has reported success. A field report of 2026-12-05 showed a token
payment on Polygon that a node accepted and that no node knew afterwards. The
sender's approval, sent two seconds earlier, had taken nonce *n* one second
before the payment was reported as sent, and the chain holds no transaction of
the sender with nonce *n* + 1. The payment's raw bytes, supplied by the
reporter afterwards, hash to the reported transaction id and carry nonce *n*,
the approval's nonce. The following binds Reloaded:

1. **Record.** When a broadcast of step 2 is accepted, the running node
   records the nonce of that transaction for the pair of chain and sending
   address, in memory only. A higher nonce replaces a lower one. Coins of one
   chain that send from the same address, a platform coin and its tokens,
   share the record; coins of different chains do not. The chain is the coin's
   chain id; a coin without one is keyed by the ticker of its platform coin,
   so a token and a platform of which only one has a chain id do not share
   the record.
2. **Stale answer.** When a record exists for the pair and the highest pending
   nonce that step 1 returns is not above the recorded nonce, the answer is
   stale: the nodes that answered do not know the last accepted transaction.
   Step 1 is then made again after one second, and again, for as long as the
   answer stays stale, up to 30 seconds counted from the first stale answer.
   The first stale answer of a send is logged once, at warn level:
   `[<ticker>] the nodes report pending nonce <h> for addr <address>, not
   above nonce <r> of the last accepted transaction; asking again`. A step 1
   that fails under its own rule (no node answers in six rounds) fails the
   send as before.
3. **After the bound.** When the answer is still stale after the 30 seconds,
   the record is deleted and the send goes on with the nodes' answer, as it
   would without this rule; the last accepted transaction is taken as dropped
   by the pools. A warn line says so: `[<ticker>] the nodes still report
   pending nonce <h> for addr <address> after 30 s; going on with it`. This
   rule never chooses a nonce that no node reported, so it cannot open a gap
   in the address's sequence.
4. **Where items 1 to 3 apply.** To every send that goes through steps 1 and
   2 of R35.1.12. They do not apply to the polls of step 3, nor to a nonce
   read that is not followed by step 2 in the same call.

Known cost: while step 1 is repeated under item 2, the lock that orders the
EVM sends of the node stays held. It is one lock for all EVM coins, so every
EVM send of the node, on any chain, waits with it, for up to the 30 seconds.

Not covered, left to a later release by the maintainer's decision of
2026-12-05: the nonce read of a transaction that is built and returned without
broadcast (`withdraw`, the raw-transaction signer), which neither reads nor
writes the record, so that a send right after such a transaction is broadcast,
or such a build right after a send, is not protected; a check after step 3 that the nonce was not taken by another
transaction (it would fail a send whose nonce is used on chain while no node
has a receipt for it; no swap step looks on the chain for its own payment after
such a failure today, so that look comes first); signing the transaction again
with a fresh nonce; an early end of a confirmation wait for a payment that is
absent; a bound on the wait of step 3 (D35.9). A check that only asks a node
whether it knows the hash right after the send would not tell the two cases
apart: the node that accepted the transaction knows it for as long as it has
not seen the other one.

T35.39 *A stale answer is asked again (R35.1.12A items 1 and 2).* Three stub
nodes. A first send is accepted with nonce 7. For the second send node one
answers the nonce request with HTTP 429, and nodes two and three report a
pending nonce of 7 in the first round and 8 in the second. The second
transaction shall be signed with nonce 8 and sent after the second round, and
the warn line of item 2 shall be logged once, as a whole text. No real wait of
a second: the pause is injected.

T35.40 *The bound (R35.1.12A item 3).* As T35.39, but the nodes report 7 for
the whole 30 seconds on a test clock. The second transaction shall be signed
with nonce 7, the warn line of item 3 shall be logged, and the record shall be
gone. With that second broadcast refused by the nodes, so that it writes no
new record, a third send whose nodes again report 7 shall not wait.

T35.41 *Whom the record binds (R35.1.12A items 1 and 4).* Without a record a
send does not wait, whatever the nodes report. A record made by a platform
coin's send makes the send of a token of the same chain and address wait. A
record of the same address on another chain does not. The polls of step 3
never wait under item 2.

> **Status note (2026-12-14, Reloaded-original, clean side; maintainer
> decisions of 2026-12-12 to 2026-12-15).** *One rule for every nonce
> read.* Five additions to steps 1 and 3 of R35.1.12 and to R35.1.12A. No
> sentence above is edited. Where an item below differs from "the highest
> nonce wins" of step 1, from item 3, item 4 or the "not covered" list of
> R35.1.12A, or from the unbounded wait of step 3, the item below holds
> for Reloaded. Step 2
> is unchanged. None of it is visible to a peer.
>
> 1. *The nonce the nodes agree on (step 1).* A node whose answer stands
>    alone above the others no longer decides the nonce. Of the answers of
>    one round:
>    - when a record of R35.1.12A item 1 exists for the chain and the
>      address, an answer that is not above the recorded nonce does not
>      count. An answer above it counts when it is the recorded nonce
>      plus one, which a send right after an accepted one needs, or when
>      nodes of two or more hosts report that same value. One host alone
>      thus moves the nonce to the next one and not past it, whatever the
>      other hosts report. Which nodes are read follows the policy of the
>      coin for swap evidence (chapter 51 R100), as it was fixed at
>      activation, and never the hosts that answer. With a trusted node
>      (`swap_evidence_node`, or a list of one host under
>      `swap_evidence_allow_single_host`) the read is made over the
>      trusted entries only: the entries of the list with the host and
>      port of the trusted node, whatever their scheme. The other nodes
>      of the coin are no part of the read, with and without a record:
>      not of step 1, not of the question of item 5 and not of the set
>      of step 2, also when the trusted node is silent or behind. Each
>      trusted entry is a voice of its own, and the rules of this item
>      hold among them with entries in place of hosts; the only answer of
>      a round counts alone, so one trusted node decides. When no trusted
>      entry answers step 1, the read fails as a step 1 without an answer
>      does, nothing is signed and a record is kept: `[<ticker>] no
>      trusted node answered the nonce request for addr <address>; no
>      nonce is taken`. With every other policy two hosts are needed as
>      said; with a list of two hosts both must report the value. When
>      no answer
>      counts, the round is stale and items 2 and 3 of R35.1.12A hold as
>      written. A stale round in which no answer is at or below the
>      recorded nonce has its own first line in place of the line of item
>      2: `[<ticker>] the nodes report pending nonce <h> for addr
>      <address>, more than one above nonce <r> of the last accepted
>      transaction, and no two hosts report one same value; asking
>      again`. At the bound of item 3 the
>      answers that equal the recorded nonce count, and when there is
>      none, every answer counts; a node that reports more than the nonce
>      taken there is left out and named as in the second case; the line
>      of item 3 names the nonce the read goes on with. Answers 5, 5 and 9
>      with a record of 5 that stay so to
>      the bound therefore give 5: the nonce of the recorded transaction
>      is taken again, as in the stale round of 5 and 5, since two hosts
>      still do not show that transaction after the wait;
>    - of the answers that count, when nodes of two or more hosts report one
>      same value, the highest value that nodes of two or more hosts report
>      is the nonce, and every node that reports a value above it is left
>      out of this read. Hosts are told apart as chapter 51 R100 item 7
>      tells them apart;
>    - when no two hosts report one same value, the highest answer that
>      counts is the nonce, as in step 1. Two answers that differ, and
>      answers that all differ, therefore give the highest one as before.
>
>    The set of nodes for step 2 is the nodes that reported the nonce. A
>    node left out by the second case is named in one warn line per read:
>    `[<ticker>] <host> (node <i> of <n>) reports pending nonce <h> for addr
>    <address>, above nonce <v> that nodes of <k> hosts report; it is left
>    out of this read`. The node is asked again at the next read.
> 2. *Every read of a nonce.* The read of item 1, with the wait on a stale
>    round of R35.1.12A items 2 and 3, is the nonce read of every
>    transaction the coin signs: the send of steps 1 to 3, `withdraw`, the
>    NFT withdraw and the raw-transaction signer. Those three keep their
>    limit of 30 seconds for each making of step 1, and a step 1 that
>    reaches it fails as before. The wait on a stale round is not cut by
>    that limit: it runs to its own bound (R35.1.12A item 3), where the
>    record is deleted and the read goes on, so such a read can take 30
>    seconds longer than a step 1 alone. The record and the lock of item 3
>    are those of the address whose nonce is read. A transaction that is
>    built and returned without a broadcast writes no record. A raw
>    transaction that goes through the coin's raw submission, as one of
>    `send_raw_transaction` does, and that a node accepts, writes the
>    record of its sender with its nonce, as an accepted broadcast of step
>    2 does, when the sender is the coin's own address or an address whose
>    nonce this node has read since it started (an address that has a lock
>    of item 3). A second `withdraw` from another address of the wallet is
>    thereby guarded as a second send is. A raw transaction that cannot be
>    read, or whose sender is no such address, writes none, and its
>    submission is unchanged in every case.
> 3. *The lock per chain and address.* The lock that orders the signing
>    sites of item 2 is one per pair of chain and sending address, the pair
>    of the record (R35.1.12A item 1): a platform coin and its tokens share
>    it, coins of different chains and different addresses of one chain do
>    not. The raw-transaction signer, which held no lock, holds it for its
>    read and its signing. No path holds two such locks. The "known cost"
>    of R35.1.12A is thereby that of one chain and address.
> 4. *The wait of step 3 has a bound.* The polls of step 3 end when a node
>    reports a pending nonce above the nonce of the transaction, by the
>    highest answer as before. They also end 30 seconds after the
>    acceptance, where a poll that is under way is finished first, and
>    when the node is stopping. After a read in which no
>    node answered, the next poll is made after one second, as after any
>    other poll. At the bound the send returns the transaction as accepted,
>    as it does when the wait ends by the nonce, and one warn line is
>    written: `[<ticker>] no node reports a pending nonce above <n> for
>    addr <address> 30 s after transaction <hash> was accepted; going on`.
>    The bound itself fails no swap step. The record of R35.1.12A item 1,
>    which is written at the acceptance, makes the next read of the address
>    wait on a stale round, and item 5 says what that read takes at its
>    bound. This resolves D35.9: the bound, no failure of the step that
>    waited, and the lock of item 3 as the scope of the lock held while
>    waiting.
> 5. *The recorded transaction at the bound of a stale round.* The record
>    of R35.1.12A item 1 keeps the hash of the accepted transaction beside
>    its nonce. Item 3 of R35.1.12A takes the last accepted transaction as
>    dropped when the answers are still stale after the 30 seconds. Since
>    item 4 ends the wait of step 3, a read can reach that bound while the
>    transaction is alive and the nodes only lag; its nonce, taken again,
>    would then be a used one. So at the bound, before a nonce is taken,
>    every node of the read (item 1: the nodes of the coin, or its
>    trusted entries) is asked for the recorded transaction, each within
>    the bound of one node:
>    - a node returns it, pending or in a block: the read goes on with the
>      recorded nonce plus one, and the record is kept. The set of nodes
>      for step 2 is the nodes that returned the transaction. One warn
>      line says so: `[<ticker>] the nodes still report pending nonce <h>
>      for addr <address> after 30 s, and a node returns transaction
>      <hash> of nonce <r>; going on with nonce <r+1>`. A node that
>      reports more than that nonce and did not return the transaction is
>      left out and named: `[<ticker>] <host> (node <i> of <n>) reports
>      pending nonce <h> for addr <address>, above nonce <r+1>, the nonce
>      after the last accepted transaction; it is left out of this read`.
>      A node that returned the transaction is a node of step 2 whatever
>      it reports, and is not named. One exception: when no answer of the
>      round is at or below the recorded nonce, no node lags behind the
>      record, and the recorded nonce plus one would be below what every
>      node reports. The read then ends with an error, nothing is signed
>      and the record is kept: `[<ticker>] the nodes still report pending
>      nonce <h> for addr <address> after 30 s, more than one above nonce
>      <r> of the last accepted transaction, and no two hosts report one
>      same value; no nonce is taken`. The coin needs a second host that
>      answers, or a trusted node, as its swaps do. That holds under
>      every policy; under a trusted node it is a round of trusted
>      entries that differ;
>    - no node returns it, and enough nodes answered that they do not
>      have it: every node that answered the round of step 1, or nodes
>      of two hosts, or, under a trusted node, one trusted entry. Item 3
>      of R35.1.12A
>      then holds as written, with the decision of item 1 at the bound;
>    - otherwise, when no node answered the question or too few did: the
>      read ends with an error, nothing is signed and the record is kept:
>      `[<ticker>] too few nodes answered the request for transaction
>      <hash>, the last accepted transaction of addr <address>; no nonce
>      is taken`. Silence says nothing about the transaction: a node that
>      did not answer may hold it, and its nonce, taken again, could be a
>      used one.
>
>    The nonce of the first case was reported by no node; the transaction
>    that a node returns stands for it. In that the item differs from the
>    last sentence of item 3 of R35.1.12A, and the item holds. It holds for
>    both kinds of stale round of item 1, with the exception named in the
>    first case. It holds send after send: while the nodes go on reporting
>    an old nonce and return the recorded transactions, each send takes
>    the nonce after the one before it.
>
> Known limits. The record is in memory only: after a restart, and for a
> transaction that another program sent from the same address, a
> transaction that one node alone knows, pending or just mined, is outvoted
> by item 1 when nodes of two hosts report the lower value. The new
> transaction then takes the nonce of that transaction, and only one of
> the two can be mined. The look after an accepted send (the status
> note of 2026-12-12) makes that state rare for the node's own sends. A
> coin whose nodes are of one host never takes the second case of item 1.
> A raw transaction of another address of the wallet writes the record
> only when this node read a nonce for that address since it started: one
> that is submitted after a restart, before any such read, writes none.
> A record is kept for each chain and address it was written for, for the
> life of the node. At the bound of item 5 one node that returns the
> recorded transaction is enough. When that transaction rests with one
> node alone and is never mined, the new transaction waits behind a gap.
> The look after an accepted send sends the accepted bytes to every node
> again while nodes of fewer than two hosts return it, which makes that
> state rare for a send; a transaction that reached the record through
> the raw submission has no look. With nodes that stay stale, a send takes
> up to 30 seconds in its read and up to 30 seconds in its wait of step 3.
> The request of item 5 adds up to the bound of one node to the 30
> seconds of the read. A `withdraw` that starts while a send of the same
> chain and address is in its wait of step 3 waits for the lock first and
> then on its own stale round, about a minute in all.
> With a record, one host alone is not believed about a nonce more than
> one above it, unless it is the trusted node of the coin. When another
> program moved the nonce of the address by more than one and no two hosts
> report one same value, the read waits on the stale round. At its bound
> it takes a lower nonce when a node is at or below the record: the host
> that is right refuses that transaction, and a node that lags can accept
> it though it cannot be mined. When no node is at or below the record,
> it ends with the error of item 5. Either lasts until two hosts report
> one same value; a restart ends it too, since the record is in memory. A
> coin whose list holds entries that do not answer, so that one host alone
> answers, is in that state after such a move, and needs a second host
> that answers or a trusted node (`swap_evidence_node`), as its swaps do.
> A coin listed with one host has a trusted node under
> `swap_evidence_allow_single_host` and takes its answer at once. With
> flaky nodes a read can end with the error of too few answers where it
> went on before. Under a trusted node every signing of the coin fails
> while no trusted entry answers the nonce request, also when other
> nodes of the list work, and a new transaction goes to the trusted
> entries only; before, such a coin read and sent through every node. It
> then needs its trusted node back, another node named by
> `swap_evidence_node`, or no such field and two hosts that answer. In a
> list of one host with several ports only the entries with the host and
> port of the first one are trusted. A trusted node that did not pass the
> probe of the activation is not among the nodes of the coin, which then
> signs nothing until it is enabled again with that node answering.
> The reference takes the highest answer in every case and has no bound on
> the wait (both rows, as recorded in R35.1.12); nothing else of the
> reference was checked for this note.
>
> T35.43 *The agreed nonce.* Answers 5, 5 and 7 of three hosts give 5, the
> node that reported 7 is not in the set of step 2 and is named in the warn
> line; 5, 7 and 7 give 7; 5 and 7 of two hosts give 7; 5, 6 and 7 give 7;
> two nodes of one host with 5 and one node of another host with 7 give 7;
> 5, 5, 6, 6 and 7 give 6. With a record of 5: answers 5, 5 and 6 give 6;
> answers 5, 6, 6 and 9 give 6 with the node of 9 left out; answers 5 and
> 5 are a stale round, and after the bound of R35.1.12A item 3 they give 5;
> answers 4, 4 and 5 are a stale round and give 5 after the bound, sent to
> the node of 5; answers 4, 4 and 3 are a stale round and give 4 after it;
> answers 6, 5 and 5 give 6 at once, as a payment right after its fee
> needs; answers 5, 5 and 9 are a stale round, and when they stay so to
> the bound they give 5, sent to the nodes of 5, with the node of 9 named
> in the warn line; answers 5, 5 and 9 that become 6, 6 and 9 inside the
> wait give 6 with the node of 9 left out; answers 6, 9 and 5 of three
> hosts give 6 with the node of 9 left out; answers 6 and 7 of two hosts
> give 6; answers 5, 7 and 9 of three hosts are a stale round; answers 9
> and 9 of two hosts give 9 at once, and 9 and 9 from two nodes of one
> host do not; answers 7 and 9 of two hosts, and an answer of 9 from the
> one host of a longer list that answers, are a stale round whose first
> line is the one of a round with no answer at or below the record. With
> a trusted node among three hosts: its answer of 9 beside 6 and 6 of
> the others gives 9 at once, sent to it alone; its answer of 5 beside 6
> and 6 is a stale round; when it does not answer step 1 the read fails
> with the text of item 1, with and without a record, and so it does
> when the trusted node is not among the nodes of the coin. Two trusted
> entries: 9 and 9 give 9; 9 and silence give 9; 6 and 9 give 6 with the
> entry of 9 left out; 7 and 9 are a stale round; without a record 5 and
> 7 give 7. A coin listed with one host under the single-host switch
> takes the 9 of its node at once, and with the switch off it does not.
> T35.44 *Every site.* `withdraw`, the NFT withdraw and the raw-transaction
> signer take the agreed nonce and wait on a stale round; a stale round
> there ends at the bound of R35.1.12A item 3 with the record deleted and
> not with the site's time-out, and a step 1 without an answer still fails
> at the site's limit; none of them writes the record; a raw transaction of
> the coin's own address that a node accepts through the coin's raw
> submission writes it, and so does one of another address whose nonce the
> node read before; after such a submission of nonce 5 from another
> address of the wallet, answers 6, 5 and 5 of three hosts give 6 to the
> next `withdraw` from that address; a raw transaction of an address whose
> nonce the node did not read, and one that cannot be read, write none;
> the answer of the submission is the same in each case.
> T35.45 *The lock.* Two sends of different chains do not wait for each
> other, nor do two addresses of one chain; a platform coin and its token
> on one address do; a send and a `withdraw` of one chain and address do,
> and so do a send and the raw-transaction signer.
> T35.46 *The bound of the wait.* On a test clock, nodes that never report
> a higher pending nonce: the send returns its transaction 30 seconds after
> the acceptance with the warn line; a round without an answer is followed
> by a pause of one second; a stopping node ends the wait; the next send
> waits on the stale round of the record. T35.39 to T35.41 hold unchanged.
> T35.47 *The recorded transaction at the bound.* With a record of 5 and
> its transaction, and answers 5, 5 and 5 that stay so to the bound: a
> node that returns the transaction, pending or in a block, gives 6, sent
> to the nodes that returned it, with the record kept and the warn line;
> one node of three that returns it gives 6 too; nodes that answer that
> they do not have it give 5 with the record deleted, as before; nodes
> that do not answer the question end the read with an error, nothing is
> signed and the record is kept. Two sends in a row to nodes that go on
> reporting 5 and return each recorded transaction take 6 and then 7.
> Answers 5, 5 and 9 that stay so to the bound give 6 when a node returns
> the transaction and 5 when none has it, with the node of 9 named in
> both, by the line of item 5 in the first and by the line of item 1 in
> the second; when the node of 9 returned the transaction too, it is a
> node of step 2 and is not named. A round with no answer at or below the
> record of 5 that stays so to the bound (7 and 9 of two hosts; 9 from
> the one host that answers): when a node returns the transaction, the
> read ends with the error of that case, nothing is signed, the record is
> kept, and a second read does the same; when the nodes do not have it,
> the record is deleted and 9 is taken. Under a trusted node whose
> answer of 5 stays to the bound: the transaction returned by it gives 6,
> sent to it; "not found" from it gives 5 with the record deleted; no
> answer from it ends the read with the error of too few answers, also
> when other nodes return the transaction. Two trusted entries with 7
> and 9 that stay so, one of which returns the transaction, end the read
> with the error of that case. "Not found"
> from one node while another node that answered the round fails the
> question ends the read with the error of too few answers, with the
> record kept; "not found" from every node that answered the round, from
> nodes of two hosts, or from a trusted entry gives the nonce of item 1
> at the bound with the record deleted. A record
> written by the raw submission holds the hash of the raw transaction,
> and the build-only sites take the same nonce at the bound.

> **Status note (2026-12-15, Reloaded-original, clean side; maintainer
> decision of 2026-12-15).** *A send that waits for the lock while the
> node is stopping.* One addition to item 3 of the status note of
> 2026-12-14 above. No sentence above is changed.
>
> A send that waits for the lock of item 3 when the node is stopping ends
> with an error that names the coin and the stop. It reads no nonce,
> signs nothing, broadcasts nothing, writes no record and keeps no
> transaction. `withdraw` and the raw-transaction signer already end so.
> The error of the send carries a fixed marker that says nothing was
> signed because the node is stopping; a version-two swap uses it to tell
> such a failure of its payment send from one after which a payment may
> be out (chapter 52, the status note of 2026-12-15 after R9). A legacy
> swap does not save the failure of such a send while the node is
> stopping, since it holds no kept transaction (chapter 51, the status
> note of 2026-12-15 after R58B). The reference was not checked for this
> note.
>
> T35.48 *The lock when the node is stopping.* A send that waits for the
> lock of its chain and address while another holder has it, on a node
> that is stopping, ends with the error of the stop and its marker; no
> node is asked for a nonce, no node gets a transaction, and no record is
> written.

> **Status note (2026-12-16, clean side; Reloaded-original; maintainer decisions
> of 2026-12-15 and 2026-12-16; no switch).** *The nodes of an EVM coin follow
> [chapter 64](64-node-health.md).* The note amends the node list of R35.1.7,
> the order of R35.1.8 and R35.1.9, what counts as a failure answer in R35.1.8,
> step 1 of R35.1.12, item 1 of the status note of 2026-12-12 after R35.1.12,
> and items 1, 4 and 5 of the status note of 2026-12-14 after T35.41 with the
> sentence of its known limits about a trusted node that did not pass the probe.
> No sentence above is edited; where one differs, this note holds for Reloaded.
> What it does not name stands. TRX and TRC20 coins are outside it. None of it
> is visible to a peer.
>
> (a) *One record.* Every configured node of a coin is a node of the coin for as
> long as the coin is enabled, whether or not it answered when the coin was
> enabled. A platform coin and the tokens enabled on it share one record (R64.9)
> and what is known of each node (item (c)); each keeps its own order (R35.1.7).
> A token that is enabled with a node list of its own, as the legacy `enable`
> allows, has a record of its own. The failover path and the requests to one
> node read and write the same record.
>
> (b) *What is reported.* Every exchange with a node is reported to the record
> once, whichever path made it:
> - a result is an answer, and the node counts as heard from;
> - a JSON-RPC error is judged by R64.3; without a failure there, it is an
>   answer that does not count as heard from. So "already known", "nonce too
>   low", "underpriced", a reverted call and a refused log range give no hold;
> - an HTTP status other than 2xx is judged by R64.3 with its `Retry-After` and
>   its body. When R64.3 judges the answer by a JSON-RPC error in the body (a
>   500, or a 4xx code that its table does not name, without `Retry-After`),
>   that error is the node's answer everywhere else as well, as if it had come
>   with 2xx: the caller gets its code, message and data; and a log range
>   refused in this way makes the window smaller (chapter 17). There is one
>   exception: a broadcast takes such an error for "already has it" and for the
>   text it returns, and never counts it as a refusal of the transaction,
>   because a gateway can send an error of its own in this form. The node then
>   gave no answer about the transaction, as before. Every other non-2xx answer
>   stays a transport failure. The browser build does not see `Retry-After`, so
>   a 429 there names no time;
> - no answer within 10 s of the start of the exchange is `timeout`, reported at
>   that moment, also where the caller waits longer; an exchange with a shorter
>   bound reports it at that bound. An answer that comes later, while it is
>   still waited for, is an answer (R64.4 item 6);
> - an exchange that the caller ends before that, because another node answered
>   or the work was stopped, reports nothing.
>
> (c) *The check* asks the node for `eth_chainId` and `web3_clientVersion` at
> the same time, within 10 s. It passes as soon as one of them gives a result,
> which also counts as heard from. It fails when both have failed, with the
> reason of `eth_chainId`, or `slow_down` when either gave that. When
> `eth_chainId` has passed the check, the version request goes on to its own
> end, so that the node's kind is learned. The value of `eth_chainId` is not
> compared here (D64.2). What the client version says about the nonce request of
> the node (`parity_nextNonce` or `eth_getTransactionCount`) is the node's
> *nonce kind*:
> - a result for `web3_clientVersion` sets the kind by its text, as before;
> - a definite refusal of it, which is a JSON-RPC error without a failure under
>   R64.3 or a 4xx status other than 408 and 429 without `Retry-After`, from a
>   node that answers `eth_chainId`: the node is asked `parity_nextNonce` once.
>   A result means the first kind, a definite refusal the second;
> - anything else leaves the kind as it was: unknown, when it was never known.
>
> A known kind stays until a new answer gives another one. When the kind is
> still unknown after a check, the first nonce read that needs it asks once
> more, and waits at most 10 s for that. Without a clear answer the node is read
> as one of the second kind until its next check. How that extra question ends
> is no failure of the node, but for `slow_down`: a node that serves everything
> else is not put on hold again and again for it. A node that does not offer
> `web3_clientVersion` was left out for as long as the coin was enabled; it is
> now used.
>
> (d) *When a check is made.* At most one check of a node runs at a time;
> whoever needs its outcome waits for the one that runs. A request starts the
> checks that are due (R64.6 item 2) and does not wait for them, unless it comes
> to that node: then the check ends first, and the node gets the request only
> when it passed and is otherwise passed over. A request of the failover path
> that none of its nodes answered waits, before it fails, for the checks of its
> left-out nodes that run, and asks each one that passes. When every node that a
> request may ask is left out, the request makes their checks first (R64.2 item
> 4), also of the nodes that are on hold, whatever the cause of the mark but a
> wrong chain. Here this chapter departs from R64.2 item 4: the only node a
> request may ask, such as a trusted node, is found again by the next request
> that needs it, whether it was down when the coin was enabled or failed a later
> check. The request goes on with the first node that passes. When none passes,
> it fails with `no node of <ticker> is usable: <host[:port]> (<reason>), ...`,
> the nodes named as R64.8 item 3 says. That is a transport failure for every
> caller, so what repeats a request after such a failure repeats it here as
> well.
>
> (e) *The failover path.* A request tries the nodes of the coin's order as
> R64.1 item 1 sorts them, without the left-out ones. The rotation of R35.1.9 is
> made in the coin's own order: the answering node first, then the nodes after
> it, then the nodes before it.
>
> (f) *The nonce read (step 1 of R35.1.12).* The readers are the entries that
> item 1 of the note of 2026-12-14 names, taken from the configured list: all
> nodes, or the trusted entries alone. *Enough* are nodes of two distinct hosts,
> or one trusted entry.
> - The active readers are asked first. A reader on hold, one whose hold has
>   ended and that nothing has brought back yet, and a left-out reader whose
>   check is due or runs are the *other* readers. They are asked in the same
>   round: at once when the active readers are not enough; and otherwise when
>   those have ended and either fewer than enough of them answered, or their
>   answers do not settle the nonce. They do not settle it when the round is
>   stale by item 1 of that note; when an answer above the nonce they would give
>   is left out; or when answers are counted by host, no record exists and no
>   two hosts report that nonce. A left-out reader is asked only after its check
>   has passed.
> - A round ends when every asked reader has ended. It ends earlier when a
>   reader has answered and every reader it still waits for has been one of the
>   other readers for 2 s, counted from the latest of three moments: the first
>   answer of the round, the moment that reader was asked, and the moment its
>   hold began. A reader that gives no answer for 10 s is on hold from then on
>   (item (b)). For the round, a reader whose nonce request has had no answer for
>   10 s is one of the other readers from that moment on, also when an answer to
>   another request ends its hold; the 10 s count from that request, not from a
>   check or a question for its kind before it. So one silent node does not keep
>   a round for 30 s.
> - The round that decides at the bound of a stale round (item 3 of R35.1.12A)
>   does not end early. It begins when the bound has been reached, asks every
>   reader that is not left out, on hold or not, at once, and waits for each up
>   to the 30 s of an exchange. A reader whose hold has ended is asked without a
>   check first. It is a single round: when no reader answers it, the read fails
>   as a step 1 without an answer does, and the record is kept. The limit of 30
>   s that the build-only sites keep for a step 1 does not cut it.
> - A reader that was not asked, or whose answer was not waited for, gave no
>   answer. It is no voice, and nothing is concluded from it. How answers are
>   counted does not change: with two hosts of which one is on hold, the other
>   one's answer is the answer of one host.
> - A trusted entry on hold is still asked, and no other node in its place. A
>   trusted entry that is left out gets its check first (item (d)), so a coin
>   whose trusted node was down when it was enabled signs again as soon as that
>   node answers, without being enabled again.
> - A reader whose nonce kind is unknown is asked for it as item (c) says, but
>   not in the round that decides at the bound. A node of the second kind is
>   asked `eth_getTransactionCount` for the pending state.
> - The question of item 5 of that note is asked of every reader that is not
>   left out, on hold or not, each within its bound and without a check first;
>   the 2 s do not apply. A reader that is left out gave no answer to it, and
>   never "not found".
>
> A poll of step 3 asks nodes of the whole list, also under a trusted node, as
> before. It takes them anew each time: the active ones, and those the
> transaction was sent to, on hold or not. One answer is enough for it, so it
> asks the rest only when none of these answers.
>
> (g) *The broadcast.* Step 2 of R35.1.12 goes to the nodes of the nonce read as
> before, whether or not one of them is on hold by then; under a trusted node
> that is the trusted entries alone. A second broadcast of the same bytes, the
> look after an accepted send, and the question whether any node returns a
> transaction go to every node that is not left out, on hold or not, as the
> record says at that moment. An ended hold does not delay them: they are sent
> without a check first, and the answer ends the hold. These requests, the round
> that decides at the bound and the question for the recorded transaction are
> the only exceptions to the check of R64.6 item 2. Only when every node that
> may be asked is left out do their checks come first (item (d)); nothing is
> sent to a node that is left out. "Every node refused" speaks of the nodes that
> were asked, as before. A node that was not asked did not answer that it lacks
> the transaction.
>
> *The look at the nonce before a second broadcast* (the status note of
> 2026-12-16 after R35.1.12) reads the pending nonce in a round of its own
> kind. It asks every reader that is not left out, on hold or not, at once; a
> reader whose hold has ended, and a left-out one whose check is due, gets its
> check first. It is a single round. It ends as a round of step 1 does (item
> (f)), and after 25 s at the latest, always with the answers it has, so a
> silent reader does not use up the 30 s of that look. The voices in total are
> those of the configured readers, also of those that are left out. So with two
> hosts of which one has been down since the coin was enabled, a fee or a
> payment is not broadcast again until that host answers. For a swap this adds
> no new wait: the read of the kept transaction that comes before the look needs
> two agreeing hosts or the trusted node as well (chapter 51 R100). Where that
> note says that every node is asked for K, or that K goes to every node, these
> are the nodes that are not left out. An undecided claim or refund goes to those
> of them that reported no nonce above N; when only left-out nodes remain for it,
> their checks come first.
>
> (h) *The look after an accepted send* is made for a coin whose configured
> nodes, without those left out for a wrong chain or a wrong kind, are on at
> least two hosts. Its lines count these hosts. So it runs also while one of two
> hosts is down, and ends then when the transaction is in a block or after its
> last ask.
>
> (i) *Enabling* follows R64.8. In a round every node gets its check, on hold or
> not; a check that still runs at the end of a round goes on to its 10 s, and a
> later round starts no second one beside it. The coin is enabled when the first
> node passes, and the other checks go on. When none passes, the error is
> `Transport` (R35.1.6) with the text `Failed to get client version for all
> nodes: <host[:port]> (<reason>), ...`: the text as before and after it every
> node with its last reason. That takes at most about 24 s. A URL that cannot be
> used refuses the call before any node is asked, as before.
>
> (j) *Swap reads.* Chapter 51, status note of 2026-12-16 under R100, says which
> nodes count. The agreed reads ask the nodes of the coin in the order of item
> (e). A node counts as answering for the readiness check when the record heard
> from it (R64.6 item 4). A left-out node gets its check in place of the
> readiness probe, within the bound of one attempt.
>
> (k) *Lines,* in the form of R35.1.16. The first hold of a row is logged as a
> warning, `[<ticker>] EVM RPC <host> (node <i> of <n>) is on hold for <s> s
> (<reason>)`, every later one at debug level. A node that comes back from a
> hold has one info line that ends with `answers again`. When a check fails
> while the coin is being enabled, the line `Couldn't get client version for
> node` is written once per node.
>
> *Known limits.* A node whose kind stays unknown is read as one of the second
> kind; were it of the first kind, it could leave queued transactions out of its
> count, as a node that lags does. A host that is down when the coin is enabled
> is not a second voice until it passes its check; as before, such a coin starts
> no swap meanwhile. A nonce round that does not decide at the bound can end
> without a reader that needs more than 12 s for an answer, which the 30 s of an
> exchange allowed before. A reader whose hold has ended, and whose check that a
> round starts fails before the round asks it, is asked in that round as a reader on
> hold, without a further check.
>
> T35.50 *The record (items (a), (b), (d), (e)).* Over scripted nodes: a node
> that refuses connections when the coin is enabled is used after its hold, by
> the platform and by a token; a request started while that check runs is
> answered by the other node without waiting; a held node is asked by a request
> that no other node answered; the rotation keeps the coin's own order; a
> request whose other nodes all failed is answered by a left-out node whose
> running check passes; the exchange of a node that lost to a faster one leaves
> no hold; an answer after 10 s ends the hold that the 10 s began, and the two
> are one failure.
>
> T35.51 *Answers (item (b)).* A reverted `eth_call` with HTTP 500 and one with
> HTTP 400 give the caller the code, message and data and no hold; "nonce too
> low" and an error -32000 with HTTP 500 are no refusal for the broadcast, which
> returns their text, and "already known" with HTTP 500 is "already has it"; a
> range refused with HTTP 400 makes the log window smaller; HTTP 429 with a
> JSON-RPC error in the body stays a transport failure and gives `slow_down`,
> with the time of `Retry-After`; 503 with such a body gives `server_error`.
>
> T35.52 *The check and the kind (item (c)).* A node that refuses
> `web3_clientVersion` and answers `eth_chainId` passes; its kind follows
> `parity_nextNonce`; a 503 to the version leaves a known kind as it was; a coin
> whose only node never settles its kind signs with the transaction count of
> that node; a node that never answers `web3_clientVersion` is asked for it once
> more after a check and not at every read, gets no hold for that, and is a
> voice beside another host; a version answer that comes after the one for the
> chain id sets the kind. A trusted node among three hosts that passed once,
> then failed a check with a page that is no JSON and is on hold, is checked and
> used by the next request. When no such check passes, the failure is one that a
> swap's wait repeats.
>
> T35.53 *The nonce during a hold (item (f)).* With three hosts and one on hold
> only two are asked, and the third one too when one of the two is silent. With
> two hosts and the second on hold and silent the round ends about 2 s after the
> first one's answer; with a record of 5 an answer of 6 is taken and an answer
> of 9 is a stale round. With one host on hold its answer is taken. A trusted
> entry on hold is the only one asked; a trusted entry left out is checked and
> then asked, also before its hold has ended. At the bound of a stale round a
> held reader that returns the recorded transaction gives the next nonce, and
> one that does not answer is not "not found". No round asks a left-out node for
> a nonce. Without a record, 5 and 7 of two free hosts and 5 of a held third one
> give 5, with the node of 7 left out; with a record of 5, answers 7 and 9 of
> two free hosts and 7 of a held one give 7. With two hosts, a record of 5, an
> answer of 5, and a second host whose answer of 6 needs 15 s: that answer is
> taken by the round that decides, and nonce 5 is not used again; `withdraw`
> does the same. The same holds when that host needs 15 s for every answer, its
> check included, and its hold has ended just before the bound. A round that
> decides and gets no answer is the only one, and the read fails with the record
> kept. With a record of 5, answers 6 and 8 of two free hosts and 8 of a held
> one give 8; without a record, 5, 5 and 9 of three free hosts and 9 of a held
> one give 9. An answer of the record plus one from a free reader, with no
> higher one beside it, asks no held one. A silent host whose hold has ended
> does not keep a round for 10 s. A free host that is silent for the nonce
> request while it answers another one counts as silent after 10 s: the held one
> is asked, and the round ends after about 12 s, in a poll as well.
>
> T35.54 *The broadcast during a hold (items (g), (h)).* A node that reported
> the nonce and is on hold gets the transaction; a refusal gives it no hold; a
> second broadcast goes to held nodes and not to left-out ones; a coin with two
> hosts of which one was down when it was enabled has the look. When every node
> is left out, a second broadcast is sent only after a check has passed. A poll
> after a send asks a held node that took the transaction.
>
> T35.55 *Enabling (item (i)).* A node that answers in the second round enables
> the coin; a node that needs 8 s enables it; one node of two enables it without
> waiting for the other; when none answers the call fails after three rounds
> with `Transport`, HTTP 502, and a text with both nodes as host and port and
> their reasons, without a scheme, a path or a key; the failures of the wait are
> one place in the row.
>
> T35.56 *The look at the nonce before a second broadcast (item (g)).* A reader
> on hold that reports a nonce above N is asked and counts: with a second one
> above N nothing is broadcast. With one of two hosts silent, a claim is
> broadcast before the 30 s of the look have passed, and the answer of the other
> host is used: when that one is above N, the claim goes to the silent host only.
> A left-out node gets neither the nonce question nor K before its check has
> passed and is still counted in the voices in total, so a payment beside one
> answering host is not broadcast. With two hosts of which one has been down
> since the coin was enabled, the read of a kept fee and of a kept payment does
> not decide, and the look answers *not made* for both; once that host has passed
> its check, the read decides and both are broadcast.
>
> **Status note (2026-12-19, Reloaded-original, clean side; maintainer
> decisions of 2026-12-19).** *What each node can do for a swap.* The node set
> of an EVM platform keeps, for each configured node, what the node has shown
> it can serve. A short probe after activation fills it, and the node's real
> answers keep it current. Chapter 51 (status note of 2026-12-19 on hosts that
> can read the swap history, after the keep-alives note of 2026-12-18 under
> R100) uses it for the readiness check, and `node_status` (chapter 64, status
> note of 2026-12-19 after D64.3) reports it. No existing sentence is changed.
>
> 1. *The record.* There is one record per node set of a platform, and the
>    platform's tokens share it (chapter 64 R64.9: a property learned from a
>    node stays with its family). It has an entry for every configured node.
>    Each entry holds:
>    - *Logs and window:* the logs state (serving or refused) and the node's
>      window, from chapter 17, status note of 2026-12-19 after R17.8.2.
>    - *Lookback:* unknown; reaches *d*, meaning an answer came from *d*
>      blocks below the tip; or short at *d*, meaning a request at *d* blocks
>      below the tip failed with a lookback phrase (chapter 17, the same note,
>      item 4).
>    - *Contract call:* unknown, works or failed.
>    - *Fee calls:* unknown, works or failed, for each fee method the coin
>      uses.
>    - *The last probe:* the time it ended.
>    - *Block time and tip:* the block time the node's last probe measured
>      (item 2), and the highest tip the node itself has reported.
>
>    The hold of chapter 64 is read from the node-health record and is not
>    copied.
> 2. *The swap depth.* A swap may need to read *D* blocks below the tip:
>    twice the longest default lock time of a swap of the coin, as a block
>    count, plus the reorg margin of 12 blocks.
>    - The longest default lock time is 31,200 s: the base value of chapter
>      51 R119 times 4, the factor of the settings form of R122 for a pair
>      with `BTC`, `BCH`, `BTG` or `SBTC`. The settings form is the one used
>      between nodes (R120). The factor 12 of a lightning taker coin is not
>      counted.
>    - The block time is measured by each node's probe. It reads the
>      timestamps of the node's newest block and of the block 1,000 below it.
>    - *D* uses the median of the block times the nodes have measured. With an
>      even number of them, it uses the smaller of the two middle values, so
>      that *D* errs toward the deeper side. One node with wrong timestamps
>      cannot move *D* on its own while three or more nodes have measured;
>      with two, the shorter block time decides; with one, its block time.
>    - A block time of 0 or less counts as not read. The node keeps the block
>      time it measured last.
>    - A probe that has read the block time asks at the set's *D*, not at the
>      *D* of its own block time alone.
>    - When the block time cannot be read, the probe does not ask at depth,
>      and the lookback stays as it is.
>    - When the tip is below *D*, the probe does not ask at depth either, and
>      the lookback stays as it is. A swap read that fails with a lookback
>      answer still sets the node short.
> 3. *The probe.* After a platform's activation succeeds, each node is probed
>    in the background. The activation does not wait for it, and its answer is
>    unchanged.
>    - *What it asks:* the two blocks of item 2; an `eth_call` of the swap
>      contract's payment state for the zero id; `eth_getLogs` of the swap
>      contract over the newest block; `eth_getLogs` over the one block at *D*
>      below the tip; and each fee method the coin uses.
>    - *Bounds:* each request has the per-node cutoff of §35.1.F (10 s), and
>      the probe of one node takes at most 60 s.
>    - *Node health:* answers and failures count for node health like any
>      other answer (chapter 64).
>    - *A held node:* it is not probed. When its hold ends, it is probed once
>      after a random delay of up to 60 s.
>    - *The hourly probe:* each node is probed again once an hour. A node's
>      first hourly probe comes at a random point of its first hour, so the
>      probes of a node set are spread.
>    - *Tokens:* a token's activation starts no probe of its own.
> 4. *Learning from answers.* Every answer of a node updates its entry, not
>    only the probe's, whichever swap read sent the request:
>    - *Lookback:* an answered log read whose range starts *d* blocks below
>      the tip raises "reaches" to *d*, and a short at or below *d* ends. A
>      log read at *d* that fails with a lookback phrase sets "short at *d*"
>      when that is lower than the short the entry has, or when it has none.
>      A state read (`eth_call`, a balance, a nonce or code at a past block)
>      teaches nothing about the lookback: a node that keeps only recent
>      state still serves the logs a swap reads. The depth is counted from
>      the highest tip the answering node itself has reported, in an answer
>      to `eth_blockNumber` or to a read of the newest block; a tip another
>      node reports does not move it. While the node has reported no tip, a
>      log read teaches nothing, and a read at the tip teaches nothing.
>    - *Contract call:* an answered `eth_call` of the swap contract sets
>      "works".
>    - *Logs and window:* chapter 17's note sets them.
>    - *Rate limits:* they give a hold, as before.
>    - *What the probe alone sets:* "failed" for the contract call and for a
>      fee method, and only when the node answered with an error or with a
>      result that cannot be read; a request without an answer sets nothing.
>      A failed swap read of these kinds is too often caused by the request
>      itself.
> 5. *Able for swap reads.* A node is *able* when:
>    - its logs state is serving; and
>    - its lookback is not short at a depth at or below *D*.
>
>    Unknown counts as able, so a node not yet probed is not left out. While
>    *D* is unknown, a short never makes a node not able. A node's hold does
>    not change whether it is able; the readiness check of R100 already
>    counts only hosts that answer.
> 6. *Log lines.* All lines are in the R35.1.16 form.
>    - One WARN line per node and coin session when the node first becomes
>      short at a depth at or below *D*, naming the depth.
>    - One INFO line when it is no longer short at or below *D*.
>    - A refused node writes the lines of chapter 17's note.
>    - A failed contract or fee call found by the probe writes one INFO line
>      per node and session.
>
> A log line is not peer-visible, and the probe adds requests of public
> methods only, so no switch exists. The reference's behavior was not
> checked.
>
> T35.57 *The probe.* Over scripted nodes, an activation answers before its
> probe ends. The probe fills each entry. A held node is not probed, and is
> probed once after its hold ends. Tokens of the platform start no probe. The
> probe of one node stays within its bounds.
>
> T35.58 *Depth.* With a block time of 12 s and a longest default lock time of
> 7,800 s, both set by the test, *D* is 1,312 blocks. The longest default
> lock time the probe uses is 31,200 s; with a block time of 12 s it gives a
> *D* of 5,212 blocks. A node that answers the deep log request reaches *D*.
> A node that fails it with "missing trie node" is short and not able. When
> the block time cannot be read, there is no deep request and the lookback
> stays unknown. Three nodes that measure 12 s, 12 s and 1 s give the *D* of
> 12 s; two nodes that measure 12 s and 3 s give the *D* of 3 s.
>
> T35.59 *Learning.* A swap log read answered at depth *d* raises "reaches"
> to *d*. A log read that fails with a lookback phrase sets "short". A state
> read at a past block that fails with "missing trie node" changes nothing.
> An answered `eth_call` sets "works". A failed swap `eth_call` changes
> nothing. A log read is counted from the answering node's own tip: a higher
> tip that another node reports raises no "reaches" and moves no short, and a
> read from a node that has reported no tip changes nothing.
>
> T35.60 *Able.* Serving and unknown is able; serving and reaching *D* is
> able. Refused is not able; short at *D* or below is not able. A held node
> is as able as it is without its hold.
>
> T35.61 *Log lines.* A node short at *D* writes one WARN line, then one INFO
> line when it reaches *D* again. A probe that finds a failed fee call writes
> one INFO line.

> **Status note (2026-12-21, Reloaded-original, clean side).** *A node that
> serves logs only through a filter.* Chapter 17, status note of 2026-12-21
> after R17.8.2, lets a node whose logs state is refused serve log reads
> through a filter. This note adds that route to the record, the probe and
> "able" of the note above. No existing sentence is changed.
>
> 1. *The record.* The record of a node also covers its filter state of
>    chapter 17 (unknown, works, or not usable since a time). Like the logs
>    state, it is kept once per platform and shared by the tokens.
> 2. *The probe.* For a node whose logs state is refused, the two log
>    requests of item 3 of the note above, over the newest block and over the
>    one block at *D* below the tip, go through the filter route, unless that
>    route is not usable. For a serving node they stay `eth_getLogs`.
> 3. *Learning.* A log read through the filter route teaches the lookback as
>    item 4 of the note above says for a log read, counted from the node's
>    own tip.
> 4. *Able.* Item 5 of the note above reads: a node is able when its logs
>    state is serving, or when its logs state is refused and its filter state
>    is works; and in both cases its lookback is not short at a depth at or
>    below *D*. A refused node whose filter state is unknown or not usable is
>    not able, as before.
>
> T35.62 *A node that serves logs only through a filter.* A scripted node that
> refuses `eth_getLogs` and serves filters is probed through the filter route
> at the tip and at *D*; it becomes works and reaches *D*, and is able. The
> same node with a short at *D* through the filter route is not able. A
> refused node whose filter state is unknown or not usable is not able.

> **Status note (2026-12-23, Reloaded-original, clean side; maintainer
> decision of 2026-12-23).** *A node whose probe log reads fail at the HTTP
> level.* Some public nodes answer every other method and answer every
> `eth_getLogs` request with HTTP 429, or with another failure status, and
> no JSON-RPC error. Such an answer never sets the logs state refused
> (chapter 17), and the probe's log requests teach the lookback nothing, so
> under the two notes above the node stays unknown and counts as able. This
> note adds one mark to the record. No existing sentence is changed.
>
> 1. *The mark.* The record of a node also holds *log probe failed*: none,
>    or failed since a time, with a reason, `slow_down` or `http_status`.
>    Like the lookback, it is kept once per platform and shared by the
>    tokens.
> 2. *What sets it.* Only the probe of item 3 of the note after T35.56. A
>    log request of the probe, over the newest block or at *D*, through
>    `eth_getLogs` or through the filter route, sets the mark when:
>    - it ends with an HTTP status outside 2xx that is judged by the status
>      itself, not by a JSON-RPC error in its body (chapter 64 R64.3 item 2;
>      reason `slow_down` for 429, `http_status` for any other status), or
>      with a JSON-RPC error that chapter 64 reads as `slow_down` (code 429
>      or a rate phrase; reason `slow_down`); and
>    - the node gave an answer, a result or a JSON-RPC error, to at least one
>      request of the same probe that is not a log request. The probe asks for
>      the logs only after the node has answered its read of the newest block,
>      so this holds for every log request of a probe; the condition keeps the
>      rule true if that order ever changes.
>
>    A request without an answer (no connection, a timeout) sets nothing, and
>    neither does a probe in which the node answered nothing else. A JSON-RPC
>    error of any other kind keeps the rules of chapter 17 and of the note
>    after T35.56. A swap read that fails in the same way sets nothing. An
>    already set mark keeps its time; the reason is the latest one.
> 3. *What ends it.* A log read of the node answered with a result, through
>    `eth_getLogs` or through the filter route, at any depth, the tip
>    included, by the probe or by any swap read. Ending the mark leaves the
>    lookback as it is.
> 4. *Able.* Item 5 of the note after T35.56, as the note above reads it,
>    gains one condition: the node's log probe has not failed. While the mark
>    is set, the node is not able, whatever its logs state, filter state and
>    lookback are.
> 5. *Holds.* The hold that chapter 64 gives the same answer is unchanged.
> 6. *`node_status`.* Each element of `nodes` gains `log_probe_failed`:
>    `null`, or `{"reason": r, "since": t}` with `r` one of `"slow_down"` and
>    `"http_status"` and `t` a Unix time in seconds. `able` follows item 4.
> 7. *Log lines.* In the R35.1.16 form: one WARN line per node and coin
>    session when the mark is first set, naming the reason; one INFO line
>    when it ends. No line holds more of the node than the R35.1.14 form, or
>    the node's own answer text.
>
> A log line and a `node_status` field are not peer-visible, and the probe
> sends nothing new, so no switch exists. The reference's behavior was not
> checked.
>
> T35.67 *A node whose probe log reads fail at the HTTP level.* A scripted
> node answers every `eth_getLogs` with HTTP 429 and no JSON-RPC body, and
> every other request with a result. After its probe the node has the mark
> with reason `slow_down`, is not able, and `node_status` shows
> `log_probe_failed` and `able: false`. One later log read of the node
> answered with a result ends the mark, and the node is able again. The same
> node answering `eth_getLogs` with HTTP 503 gets reason `http_status`. A
> node that times out on every request, and a node that answers
> `eth_getLogs` with a JSON-RPC error that is no rate error, get no mark. A
> swap log read that gets HTTP 429 sets no mark. The WARN line is written
> once per node and session.

> **Status note (2026-12-26, Reloaded-original, clean side; maintainer
> decision of 2026-12-26).** *Counting the requests sent to EVM nodes.*
> Stage 0 of the plan `evm-call-grouping-and-caching`: before any request is
> saved, the node counts what it sends and who asked for it. This note adds
> the count. No existing sentence is changed, and no request changes.
>
> 1. *What is counted.* Every JSON-RPC request the EVM coin layer sends to a
>    node of the family's JSON-RPC platforms: the requests of R35.1.8 and of
>    each node's direct transport, the checks of chapter 64 R64.6, the probe
>    of the note after T35.56, and the filter route of chapter 17. The TRON
>    family is not counted. One attempt at one node counts once, when it is
>    sent, whether or not an answer comes. A request that moves on to a second
>    node counts once at each node. An exchange kept past its cutoff
>    (D35.11) is one attempt. Each request of a JSON-RPC batch counts as its
>    own method.
> 2. *Keys.* Each count has four keys: the platform (a token counts on its
>    platform), the node (its R35.1.14 host name and position), the method,
>    and the *caller*. The caller is a fixed word set where the read starts.
>    It is never taken from a request or an answer.
>    - `my_balance`: the balance requests of the client.
>    - `balance_watch`: the maker balance watch, and the recalculation that
>      follows a balance change.
>    - `order_check`: the checks of `setprice`, `update_maker_order`,
>      `buy`, `sell` and their order-loop repeats.
>    - `trade_preimage`: `trade_preimage`.
>    - `max_volume`: `max_maker_vol` and `max_taker_vol`.
>    - `readiness`: the readiness check before a pause or a swap (chapter
>      51 R100).
>    - `probe`: the probe of the note after T35.56.
>    - `node_check`: the checks of chapter 64 R64.6, whoever's request
>      started them.
>    - `swap`: the swap state machines, v1 and v2, and their recovery.
>    - `withdraw`: withdraw and the broadcast of a signed transaction.
>    - `history`: the transaction history.
>    - `stream`: the balance and fee streams.
>    - `activation`: the activation of a coin or token.
>    - `other`: any read whose start sets no caller.
>
>    When a read with a caller starts another one, the inner caller counts.
>    The caller does not pass to work started as a task of its own: such
>    work counts under `other` unless it sets its own caller, so `other`
>    can also hold reads of the swap, history and stream kinds. A token
>    activated with a node list of its own counts on those nodes, apart
>    from its platform, and gets no log line (item 5).
> 3. *Lifetime.* The counts start at zero when the platform is activated,
>    are kept in memory only, and end with the platform's coin session.
> 4. *`node_status`.* The answer for an EVM coin gains:
>    - `calls_since`: the Unix time in seconds at which the counts started,
>      `null` for a coin without nodes;
>    - in each element of `nodes`, `calls`: `{"total": n, "by_method":
>      {"<method>": n, ...}}`;
>    - `calls_by_caller`: `{"<caller>": {"total": n, "by_method":
>      {"<method>": n, ...}}, ...}` over all nodes of the platform, with
>      only the callers that sent a request.
>
>    The totals of `nodes` and of `calls_by_caller` add up to the same
>    number.
> 5. *Log line.* Every 3600 s, per platform, one INFO line in the R35.1.16
>    form when at least one request was sent in that time:
>    `[<ticker>] EVM node requests in the last 3600 s: <n>; by method:
>    <method> <n>, ...; by caller: <caller> <n>, ...`. Each list is sorted
>    by count, highest first. No line is written for a time without
>    requests. The line names no node; the per-node counts are in
>    `node_status`.
>
> A `node_status` field and a log line are not peer-visible, and counting
> sends nothing, so no switch exists. The reference's behavior was not
> checked.
>
> T35.68 *Counting the requests sent to EVM nodes.* Scripted nodes:
> - A request answered by the first node counts once on that node.
> - A request that fails at the first node and is answered by the second
>   counts once on each.
> - A batch of two methods counts each method once.
> - A check before a request counts under `node_check`, whatever the
>   request's caller.
> - A read started under `my_balance` counts under `my_balance`.
> - A read started under `my_balance` that starts a read under `probe`
>   counts that read under `probe`.
> - A read with no caller counts under `other`.
> - A token's read counts on its platform.
> - `node_status` shows `calls_since`, `calls` per node and
>   `calls_by_caller`, and their totals agree.
> - The log line appears after a 3600 s window with requests, with both
>   lists sorted, and does not appear after a window without requests.
>
> T35.69 *The bot-loop baseline.* On a local EVM chain with the platform
> coin and one token enabled and maker orders placed, a loop of client
> requests (`my_balance` for both coins, `orderbook`, a price-only
> `update_maker_order`, `trade_preimage`) runs for a fixed number of passes.
> The counts in `node_status` are recorded in the test output as the
> baseline of the plan. The test asserts:
> - each `my_balance` call adds one request under `my_balance`
>   (`eth_getBalance` for the platform coin, `eth_call` for the token);
> - a price-only `update_maker_order` and `orderbook` add no request under
>   their callers;
> - the totals agree as in T35.68.

> **Status note (2026-12-27, Reloaded-original, clean side; maintainer
> decisions of 2026-12-26 and 2026-12-27).** *Cached balance and allowance
> reads for the order-time checks.* Stage 1 of the plan
> `evm-call-grouping-and-caching`, first part: the balance and allowance
> reads that a client's order-time requests repeat are answered from a
> short-lived cache. This note adds the cache. No existing sentence is
> changed, and no request of a swap changes.
>
> 1. *Two ways to read.* The coin's balance read, the read of the platform
>    coin's balance for a token's fee, and the read of a token's allowance
>    for the swap contract stay as they are: each one sends a request. A
>    *cached read* is a second way, used only by the callers of item 4. Only
>    the plain way serves:
>    - the balance and fee checks at the start of a swap, v1 and v2, maker
>      and taker;
>    - the agreed reads of chapter 51 R100 and every read under them;
>    - the payment, spend and refund searches and the confirmation waits;
>    - the nonce;
>    - the allowance and fee readings before a payment, an approval or any
>      other broadcast;
>    - withdraw.
> 2. *The cache.* One cache per platform, shared by the platform coin and its
>    tokens. An entry is keyed by the own address and the asset (the platform
>    coin, or a token's contract) and holds the amount and the time it was
>    read. There are two kinds of entry: a balance, and a token's allowance
>    for a spender (the swap contract, or the spender that a
>    `get_token_allowance` request with `cached: true` names; the spender is
>    part of the key). Only an answer is stored; an error is never
>    stored, and the next read asks again. The cache is kept in memory only
>    and ends with the platform's coin session.
> 3. *How long an entry lives.*
>    - An entry lives up to `balance_cache_secs` seconds, an integer from 0
>      to 3600 in the coins-file entry, 60 if absent (decision D1). It holds
>      for both kinds: an allowance entry lives as long as a balance entry
>      of the same token. A token's own entry wins over its platform's. The
>      value 0 switches the cache off for that coin: each read sends a
>      request. Any other value makes the activation fail with an error
>      naming the key.
>    - Every broadcast the node makes on the platform drops every entry of
>      the platform, all addresses and assets: a send or withdraw, an
>      approval, a swap payment, spend or refund, a fee raise, a rebroadcast
>      of a kept transaction, a send through an external signer, and a raw
>      transaction sent by request. The entries are dropped also when the
>      broadcast fails, since a failed broadcast may still have reached the
>      chain.
>    - A settle time follows each broadcast drop, since the node may still
>      answer with the amount from before the transaction is mined. Within
>      it, each cached read of the platform sends its own request and stores
>      nothing; a read that starts within it does not store its answer, also
>      when the answer comes after it. `my_balance` with `fresh: true` stores
>      nothing within it either. The settle time is three times the
>      platform's `avg_blocktime`, at least 15 seconds, and at most the
>      lifetime of the asking coin; an `avg_blocktime` that is absent or not
>      a positive number gives 15 seconds. A coin does not use an entry
>      that was read within its own settle time after the latest broadcast
>      drop, so an entry stored early by a coin with a shorter lifetime is
>      not served to a coin with a longer settle time. A drop by a disable
>      has no settle time.
>    - The platform's disable drops its cache; a token's disable drops the
>      token's entries.
>    - A read that was in flight when entries were dropped does not store
>      its answer, so the cache never holds an amount read before the latest
>      drop.
> 4. *Who reads through the cache.*
>    - `my_balance`, unless the request gives `fresh: true` (decision D8,
>      item 6);
>    - the maker balance watch and the recalculation after a balance change;
>    - the checks of `setprice`, `update_maker_order` (also with `max` and
>      `volume_delta`), `trade_preimage`, `max_maker_vol` and
>      `max_taker_vol`, and the repeats of these checks in the order loop;
>    - in those checks, the platform coin's balance for a token's fee, which
>      is the platform coin's own balance entry, so it is read once per
>      platform and not once per token;
>    - in those checks, a token's allowance for the swap contract in the fee
>      of the token's payment.
>
>    - `get_token_allowance` with `cached: true` (item 6).
>
>    These read fresh as before: the check of `buy` and `sell` (decision D9),
>    `get_token_allowance` without `cached: true`, the balance event stream,
>    and every read of item 1.
> 5. *One request for one entry.* Reads of the same entry that miss the cache
>    at the same time share one request, and each gets its answer or its
>    error.
> 6. *The request keys.* The two requests ask for opposite things by default,
>    so their keys are named the other way round:
>    - `my_balance` takes an optional boolean `fresh`, `false` if absent, in
>      both request forms (decision D8). Without it the balance comes
>      through the cache. With `true` the balance is read with a request,
>      and the answer is stored as a new entry. Other coins accept the key
>      and read as before.
>    - `get_token_allowance` takes an optional boolean `cached`, `false` if
>      absent. Without it the allowance is read with a request, as before,
>      and the answer is not stored. With `true` it comes through the cache,
>      for any spender the request names: the swap contract's entry, or an
>      entry for that spender.
>
>    A value of another type is an error naming the key.
> 7. *Counting (status note above).* A read answered from the cache sends and
>    counts nothing. A shared request counts once, under the caller of the
>    read that sends it.
> 8. *T35.69.* With the cache, the first `my_balance` of each coin in a time
>    of `balance_cache_secs` adds one request under `my_balance`, and later
>    ones in that time add none. T35.69 asserts this form instead of one
>    request per call, and adds one `my_balance` with `fresh: true` per coin
>    that adds one request each.
>
> The cache is local, is not peer-visible and changes no wire format. A
> client sees a balance up to `balance_cache_secs` old, unless it asks with
> `fresh: true`. After an own broadcast the cache stores nothing for the
> settle time, so the first amount it stores again is read at least that
> long after the broadcast; a transaction mined later than that still
> leaves the amount from before it until the entry ends. A check that
> passes on a cached balance can at worst let an order be placed with a
> volume that the swap start, which reads fresh, then refuses; the same
> happens today when the balance is spent between placing and matching. The
> reference's behavior was not checked.
>
> T35.70 *Cached balance reads.* Scripted nodes; a platform coin and a token:
> - two `my_balance` calls of one coin within the lifetime send one request;
>   a call after the lifetime sends one more;
> - `my_balance` with `fresh: true` sends a request each time and stores the
>   answer: a plain call right after it sends nothing;
> - with `balance_cache_secs` 0 each call sends a request;
> - a read that fails stores nothing, and the next read sends a request;
> - `balance_cache_secs` of 3601, a negative number or a string makes the
>   activation fail with an error naming the key; a token's own value wins
>   over its platform's.
>
> T35.71 *Drops.* After a withdraw of the platform coin, a withdraw of the
> token, an approval, and a broadcast that fails, the next cached read of
> each entry of the platform sends a request. A read started before a
> broadcast and answered after it does not store its answer. One second
> after a broadcast, a cached read sends a request and stores nothing, and
> so does `my_balance` with `fresh: true`; a read after the settle time
> stores its answer. With `avg_blocktime` 12 the settle time is 36 seconds,
> with 2 it is 15 seconds, without the key it is 15 seconds, and with a
> lifetime of 10 seconds it is 10 seconds. On a platform with
> `avg_blocktime` 12, a token with `balance_cache_secs` 10 stores the
> platform balance 12 seconds after a broadcast; the platform coin's read at
> 40 seconds does not use that entry and sends a request. Disabling the
> token drops its entries, with no settle time; disabling the platform
> drops all.
>
> T35.72 *One request for one entry.* Ten cached reads of one entry that
> start together send one request and all get its answer; when that request
> fails, all get the error and nothing is stored. Reads of two different
> entries send two requests.
>
> T35.73 *The platform balance shared by tokens.* Within one lifetime, the
> `setprice` checks of two tokens of one platform and the platform coin's
> `my_balance` send one `eth_getBalance`. A token's allowance for the swap
> contract is read once within the token's lifetime, and once more after an
> approval.
>
> T35.74 *The swap reads stay fresh.* With every entry of the platform
> filled with a wrong amount, the balance checks of the v1 maker and taker
> swap starts, the balance and fee reads of the v2 maker and taker starts,
> the check of `buy` and `sell`, the allowance read before a payment,
> `get_token_allowance` without `cached` and the balance stream each send
> their request and use its answer.
>
> T35.75 *The request keys.* `get_token_allowance` with `cached: true` twice
> within the lifetime sends one request, also for a spender other than the
> swap contract, and the two spenders have separate entries; without
> `cached` each call sends a request and stores nothing. `fresh` or `cached`
> given as a string is an error naming the key.

> **Status note (2026-12-31, Reloaded-original, clean side; maintainer
> decision).** *The order loop's re-check and the bot's pass send fewer
> requests.* A BNB maker reported one hour of the counts of the status note
> of 2026-12-26 after T35.67: 9,640 requests, of which 6,589 were under
> `order_check`. The note of 2026-12-27 above (item 4) and chapter 57 (status
> note of 2026-12-27 after R57.2.7, item 3) let the re-check of a missing own
> order run in every pass of the order loop, about every 2 seconds. Each
> pass that reads takes a fee reading, so a fee lifetime of 2 seconds gave
> one reading per pass. This note adds the following, together with the
> notes of the same date in chapter 38 (after R38.6.6k) and chapter 57
> (after R57.2.1 and after R57.5.3b):
> 1. *One read per window.* An own maker order that is missing from the
>    local order book is read at once: its balance, its fee and its maximum
>    volume. While it stays missing at the start of every pass, it is read
>    again only once **15 seconds** have passed since its last read. The
>    passes in between make no read for it and do not announce it. This
>    replaces, for an order that stays missing, item 3 of the chapter 57
>    note named above: a missing order is now announced within 15 seconds,
>    not within one pass. A clock that steps back counts as the window
>    having passed.
> 2. *Checks without a read still run in every pass.* An order that the
>    startup found untradable, whose pair cannot trade now, that is paused,
>    or that is hidden or waiting for the claim fee is still recognized in
>    every pass, without a read, as before. Such an order, and an order that
>    a pass found in the order book, loses its last read, so it is read at
>    once when it is missing and not held back again. An order that is
>    cancelled or filled is not among the own orders, so it is not read.
>    A read whose result the pass does not apply does not count either: when
>    a pause or a hold starts during the reads, when the order has a match
>    that has not connected, or when the read fails and the order is kept
>    (chapter 60 R60.4.6 item 5), the next pass reads the order again, as
>    before. Three events also make the next pass read the order at once
>    (a later maintainer decision): a match of the order that times out and
>    gives its volume back, a match of the order that connects, and a claim
>    fee change that shows a hidden or waiting order again and leaves it to
>    this step. So the window holds back only an order whose read was
>    applied and that is missing again with none of these events. That
>    includes an order that the step announced and that left the order book
>    before the next pass for another reason: it is read again 15 seconds
>    after the read that announced it.
> 3. *Why a fixed 15 seconds.* The window is the lowest start of a fee
>    lifetime (chapter 38, status note of 2026-12-31 after R38.6.6k). The
>    balance entries live 60 seconds by default, so a window as long as
>    their lifetime would delay a restore by up to a minute. At 15 seconds,
>    a read finds at most one new fee reading and mostly cached balances.
>    There is no switch. `balance_cache_secs` 0 and `fee_estimate_cache_secs`
>    0 still make every read reach the node.
> 4. *The bot's pass is one request.* The refresh pass of the market-making
>    bot, the updates of its orders and the creations of the missing ones,
>    runs inside one order-posting request scope. An update or creation
>    inside it joins that scope instead of opening its own. A nested scope
>    always joins the outer one. So within one pass, the orders of one chain
>    share one gas-price reading, as the consumers of one `setprice` do.
>
> T35.76 *One read per window.* A loopback node; one own maker order of a
> token, taken out of the order book after each pass; both caches off:
> - the first pass reads the token balance. Passes 0.777 seconds apart do
>   not read it again until 15 seconds have passed, and the pass at 15
>   seconds reads it. A pass whose clock stepped back reads it;
> - an order that a pass found in the order book is read at once in the next
>   pass in which it is missing;
> - an order held back as untradable within the window makes no read, and is
>   read at once in the first pass after it is no longer held back;
> - an order whose read was not applied, because its match had not
>   connected or because the read failed and the order was kept, is read
>   again in the next pass;
> - an order the step announced, which then left the order book, is read
>   in the next pass after its match timed out, after its match connected,
>   and after the claim fee showed it again; with none of these it waits
>   for the window.
>
> T35.77 *The bot's pass is one request.* Two bot orders of two tokens of
> one chain, with `fee_estimate_cache_secs` 0: one refresh pass updates both
> orders, keeps them and sends one `eth_gasPrice`. Two separate
> `update_maker_order` calls send two.
>
> T35.78 *An hour of a BNB-like maker.* A loopback node whose platform entry
> has `avg_blocktime` 0.45 and `max_eth_tx_type` 0. It answers as the BNB
> nodes did: a stable gas price of 0.05 gwei, and a fee history with a base
> fee of zero and rewards that jump from block to block. One token order with
> no allowance stays missing. The re-check runs every 2 seconds
> and a bot pass every 30 seconds, on a test clock, for one simulated hour.
> The counts that `node_status` shows (status note of 2026-12-26 after
> T35.67), summed over the platform and its tokens, stay within these
> bounds: no `eth_feeHistory`, at most 100 `eth_gasPrice`, 80
> `eth_estimateGas`, 600 `eth_call` and 100 `eth_getBalance`, and 900
> requests in all. Two variants run the same hour:
> - the node's gas price wanders by 1 percent between answers (1.01, 0.99
>   and 1 gwei in turn). It stays within the same `eth_gasPrice` bound as a
>   stable price, by the band of chapter 38 (status note of 2026-12-31 after
>   R38.6.6k, item 4);
> - a `sell` of the token is checked with each bot pass, as `sell` checks
>   it. Its reads stay fresh (decision D9), and so does the estimate of the
>   `approve` in its sender fee, which asks every fee source: one
>   `eth_feeHistory` per check. The taker-fee send is estimated once per
>   balance lifetime (chapter 57, status note of 2026-12-31 after R57.5.3b,
>   item 6). The bounds are 120 `eth_feeHistory`, 300 `eth_gasPrice`, 260
>   `eth_estimateGas` and 320 `eth_getBalance`;
> - an Arbitrum-like chain: `avg_blocktime` 0.25, `max_eth_tx_type` 2, a
>   stable `eth_gasPrice` of 0.01 gwei and a base fee that differs at every
>   answer by more than the band, so the legacy gas price differs at every
>   reading and its lifetime stays at the start value. A `sell` is checked
>   with each bot pass. Every coin of this drive is built on its own, as
>   the legacy `enable` builds a token: each has a node set of its own,
>   which counts the requests that coin sends. The gas-price reading and
>   the read cache are still shared under the platform's ticker. The
>   resolutions that price no estimate, which are the misses of the shared
>   reading, stay within 260 (3,600 / 15 plus a margin). The estimates
>   count on the token's node set and none on the platform's. At most 260
>   `eth_estimateGas` and 600 `eth_feeHistory` are sent.
>
> T35.78 also runs an hour of an L2-like chain: `avg_blocktime` 0.25,
> `max_eth_tx_type` 2, `swap_gas_fee_policy` `Medium`, an `eth_gasPrice` of
> 0.001 gwei, and a token whose allowance for the swap contract covers the
> order, so no `approve` is estimated. The bot pass and the re-check run at
> the same time, so their readings can miss together. Two base fees are
> driven:
> - a base fee near zero, 2.9 to 3.2 million wei, which moves at each answer
>   by much less than 1 million wei. The legacy gas price stays within the
>   band, so its lifetime doubles up to the cap. At most 60 `eth_gasPrice`
>   and 60 `eth_feeHistory` are sent;
> - a base fee near 50 million wei, which moves by several percent at each
>   answer, more than the band. At most 260 `eth_gasPrice` and 260
>   `eth_feeHistory` are sent.
>
> In both, no `eth_estimateGas` is sent.
>
> The same drive, with the constants and paths before this note and the
> notes it names, against the counts with them. One run of each row; the
> counts of a row whose readings miss together vary a little between runs:
>
> | Hour | `eth_gasPrice` | `eth_feeHistory` | `eth_estimateGas` | `eth_call` | `eth_getBalance` | All |
> |---|---|---|---|---|---|---|
> | BNB-like, before | 1,936 | 1,936 | 1,920 | 480 | 60 | 6,332 |
> | BNB-like, after | 71 | 0 | 60 | 480 | 60 | 671 |
> | Wandering price, before | 3,387 | 3,387 | 1,920 | 480 | 60 | 9,234 |
> | Wandering price, after | 71 | 0 | 60 | 480 | 60 | 671 |
> | With a `sell` check, before | 2,176 | 2,176 | 2,160 | 720 | 300 | 7,532 |
> | With a `sell` check, after | 251 | 120 | 240 | 720 | 300 | 1,631 |
> | Arbitrum-like, before | 3,952 | 3,952 | 2,160 | 720 | 300 | 11,084 |
> | Arbitrum-like, lowest lifetime 15 s only | 2,395 | 2,395 | 2,160 | 720 | 300 | 7,970 |
> | Arbitrum-like, after | 300 | 300 | 240 | 720 | 300 | 1,860 |
> | L2, base fee near zero, before | 2,016 | 2,016 | 0 | 480 | 60 | 4,572 |
> | L2, near zero, lowest lifetime 15 s only | 248 | 248 | 0 | 480 | 60 | 1,036 |
> | L2, near zero, with the band | 12 | 12 | 0 | 480 | 60 | 564 |
> | L2, near zero, after | 11 | 11 | 0 | 480 | 60 | 562 |
> | L2, moving base fee, before | 2,016 | 2,016 | 0 | 480 | 60 | 4,572 |
> | L2, moving, lowest lifetime 15 s only | 251 | 251 | 0 | 480 | 60 | 1,042 |
> | L2, moving, with the band | 216 | 216 | 0 | 480 | 60 | 972 |
> | L2, moving, after | 188 | 188 | 0 | 480 | 60 | 916 |
>
> The rows "lowest lifetime 15 s only" and "with the band" keep every other
> path of this note and of the notes it names as before. "After" adds one
> fetch for readings that miss together (chapter 38, status note of
> 2026-12-31 after R38.6.6k, item 5). In the Arbitrum-like hour, the
> platform's node set counted 228 `eth_gasPrice` before and 15 after, and
> the token's 3,724 before and 285 after; all `eth_estimateGas` count on the
> token's node set.
>
> In this drive the bot's pass runs without a caller of its own, so 240 of
> the `eth_call` in each row are counted under `other`.

> **Status note (2027-01-01, Reloaded-original, clean side; maintainer
> decision of 2027-01-01).** *Balance reads in one call, and one balance watch
> per platform.* The notes of 2026-12-27 after T35.69 and of 2026-12-31 after
> T35.75 cache the order-time balance and allowance reads of an EVM platform.
> This note groups those reads, runs one balance watch per platform, lets
> the lifetime be set in blocks and for the whole node, and lets
> `my_balance` with `fresh: true` read the group. No existing sentence is changed. Item 9 amends item 6 of
> the note of 2026-12-27 for `my_balance` with `fresh: true` only; otherwise
> the hard rule of that note holds as written: the swap starts (v1 and v2),
> `buy` and `sell`, the agreed reads of chapter 51 R100, the allowance read
> right before a payment, withdraw, every fresh read and every swap and
> watcher path send their own single request, and none of them reaches a
> grouped read.
> 1. *The key.* The coins-file entry of a platform coin may name a Multicall3
>    contract in `multicall3_address`, a string of `0x` and 40 hex digits.
>    There is no built-in address; without the key nothing of items 2 to 5
>    happens. A token uses its platform coin's entry. A value that is not such
>    a string fails the activation of the platform coin and of a token over
>    it, with an error that names the key and does not repeat the value.
> 2. *The check.* Before the first grouped read of a session the node asks
>    `eth_getCode` at the address, through the platform coin's nodes. Code of
>    any length is a pass; the code is not compared with anything. An empty
>    answer ends the grouped reads of the platform for the session, with one
>    INFO line. A transport error or an error answer is no result: the read
>    falls back (item 5) and the check is asked again at a later grouped
>    read. The session ends with the platform's registration, disable or
>    `make_passive`.
> 3. *The group.* The group of a platform is the platform coin's balance and,
>    for each enabled ERC-20 token of the platform with the same own address
>    and the same nodes (the node set it shares with the platform coin, or an
>    own node set over the same node list in the same order), its balance and
>    its allowance for its swap contract. A token with other nodes is read on
>    its own. One `eth_call` of `aggregate3((address,bool,bytes)[])` to the
>    contract carries them, with `allowFailure` set on each: the platform
>    coin's balance as `getEthBalance(owner)`, each token's as
>    `balanceOf(owner)` and each allowance as `allowance(owner, spender)`. The
>    call goes through the platform coin's node set as a single read of it
>    does (chapter 64, status note of 2027-01-01). `node_status` counts it as
>    one `eth_call` under the caller of the read that started it.
> 4. *When the group is read.* Only a cached read of an entry of the group
>    can start it: on a miss, the whole group is read and each answer is
>    stored as an entry with its usual lifetime. A miss while a grouped read
>    that answers the entry is in flight joins it; one grouped read is in
>    flight per platform. A miss of an entry whose own single read is in
>    flight joins that read. The rules of the note of 2026-12-27 hold: a
>    grouped read in flight across a drop stores nothing, a read within the
>    settle time after a broadcast is a single read that stores nothing, and
>    with a lifetime of 0 every read is a single read. An allowance for
>    another spender is not in the group.
> 5. *The fallback.* When the grouped read fails as a whole -- no code, a
>    transport error, an error answer such as a revert, or an answer that
>    does not decode as the result of `aggregate3` with one result per inner
>    call -- the read that asked reads its entry with its own single read, as
>    without the key, and the grouped read is not started again for one
>    lifetime of the asking coin. An inner call that failed, or that answered
>    anything but one 32-byte word, is not stored, and only that entry is read
>    with its single read.
> 6. *Not in this change.* The tip tracker and the HTTP log filter of the
>    plan `evm-call-grouping-and-caching` (its items 7a and 7b) are not in
>    this change; the maintainer decision of 2027-01-01 moves them to a later
>    change. The balance watch of item 7 sends no `eth_blockNumber`,
>    `eth_newFilter`, `eth_getFilterChanges` or `eth_getLogs` of its own.
> 7. *One balance watch per platform.* The watch of chapter 60 R60.4.5 and
>    R60.4.6 runs once per EVM platform for the platform coin and its ERC-20
>    tokens, in place of one watch per base coin; the coins of every other
>    family keep their own. It runs while one of its base coins has a maker
>    order, every 30 seconds as before. Each poll reads the balance of each
>    watched base coin through the cache, so on a platform with a group the
>    first miss reads all of them in one call, and a poll within the
>    lifetime reads nothing. A base coin whose balance differs from the last
>    one seen runs the balance handlers once, under the caller
>    `balance_watch`, as before. A base coin whose last order leaves is taken
>    out of the watch; the watch ends with its last base coin. A wake of
>    item 9 ends the pause at once for one poll; the next pause of 30
>    seconds starts after that poll.
> 8. *The lifetime in seconds or blocks.* Besides `balance_cache_secs`
>    (unchanged), a coin's coins-file entry may set `balance_cache_blocks`, a
>    positive integer number of blocks, and `MM2.json` may set
>    `evm_balance_cache_secs` (an integer from 0 to 3600, seconds) and
>    `evm_balance_cache_blocks` (a positive integer, blocks). For each of the
>    two units on its own, the coin's own entry, then for a token its
>    platform coin's entry, gives the value; without either, the `MM2.json`
>    key does. A number of blocks gives its value times the platform coin's
>    `avg_blocktime` in seconds, at least 60 and at most 900; a platform
>    without an `avg_blocktime` that is a positive number gets 60. When both
>    units resolve to a value, the shorter lifetime wins; only values that are
>    set count, so the default of 60 seconds never shortens a number of
>    blocks. A resolved 0 seconds is no cache. With nothing set the lifetime is
>    60 seconds, as before. The lifetime is that of the coin's balance and
>    allowance entries, read grouped or single; it also bounds the pause after
>    a failed group (item 5), and the settle time is capped at it as before.
>    The broadcast drops and the lifetime of the order-time gas estimates
>    (chapter 57, status note of 2027-01-01 after R57.5.3b) do not change. A
>    value of the wrong form is an error that names the key and not the
>    value: a key of a coins-file entry fails the activation of the coin (and
>    of a token that reads the entry), a key of `MM2.json` stops the node's
>    start, as a bad top-level `fee_estimate_cache_secs` does; the error text
>    of `balance_cache_secs` is unchanged.
> 9. *The fresh read of the group.* On a platform with a group (items 1 to
>    3), `my_balance` with `fresh: true` of a member reads the whole group
>    in one grouped read, not joined with a read in flight, and stores every
>    answer under the generation rule; the coin's answer is the one of its
>    entry. Within the settle time after a broadcast drop, for one lifetime
>    after a failed group or a failed inner call of the entry, and without
>    the key or code, it is the single read of the coin as before, and
>    within the settle time nothing is stored. A group that fails now, or
>    whose inner call of the coin's entry fails, falls back to the coin's
>    single read, as item 5 says. Each entry that a fresh read stores in
>    place of one of another amount, of any age, or where none was held (as
>    after the drop of an own broadcast, once its settle time is over),
>    wakes the balance watch of the platform (item 7) for one poll, at most
>    once per platform in 5 seconds; a change within that time is seen by
>    the poll of the wake before it or by the next regular poll. A cached
>    read wakes nothing. The woken poll reads the entries that the fresh
>    read stored from the cache, with no request, and runs the balance
>    handlers of a base coin only when its balance differs from the one the
>    watch saw last. The request stays under the caller `my_balance`; no
>    swap path reads it.
>
> T35.79 *The key.* Without the key a balance is its single read and no code
> is asked for. A value of the wrong form fails the activation of the
> platform coin and of a token over it, naming the key.
>
> T35.80 *The check.* `eth_getCode` is sent once per session, also over
> several lifetimes; the registration of the platform starts a new session.
> With no code every entry is read alone for the session and the code is not
> asked for again. A check whose exchange fails leaves the state unknown and
> is sent again one lifetime later.
>
> T35.81 *The group.* A miss of one token's balance sends the code check and
> one `aggregate3`, counted as one `eth_call` under the caller of the read;
> the platform coin's balance, the other token's balance and both allowances
> are then answered from the cache. After the lifetime one miss reads the
> group again. An allowance for another spender is read alone.
>
> T35.82 *The fallback.* A failed inner call reads only its own entry alone
> and stores that answer; the other entries of the group were stored. A
> grouped call answered with an error or with an answer that does not decode
> is sent once; the entries asked for are read alone, and the group is tried
> again after one lifetime.
>
> T35.83 *Single flight, drops and the settle time.* Four reads of three
> entries that miss together send one `aggregate3` and nothing else. A
> grouped call answered after a broadcast drop stores nothing; within the
> settle time reads are single reads; after it the group is read again. With
> `balance_cache_secs` 0 nothing is grouped.
>
> T35.84 *The hard rule at the coin layer.* Fresh balance and allowance
> reads, the platform balance read fresh, and the plain balance and
> allowance reads each send their single request, with a Multicall3 address
> and code present: no `aggregate3` and no `eth_getCode`. The refreshed
> balance of `my_balance` with `fresh: true` is row T35.91.
>
> T35.85 *Not used.*
>
> T35.86 *Not used.*
>
> T35.87 *The watch of a platform.* The platform coin and its tokens are EVM
> coins of one platform and a coin without an entry is not. The first base
> coin starts the watch of the platform, the second joins it, a coin without
> an order does not; no watch of one coin is registered. A poll reads both
> watched tokens in one grouped call; the polls within the lifetime of 300
> seconds read nothing, also after a change on the chain; the first poll
> after it reads the group again in one grouped call. The watch loses a base coin with its
> last order and ends with the last one.
>
> T35.88 *The hard rule at the entry points.* With the key and code present,
> an order-time check groups; afterwards the checks of the v1 swap starts,
> in both modes, and `buy` and `sell` refuse on the node's fresh answers and
> send no `aggregate3` and no `eth_getCode`.
>
> T35.89 *An hour of a maker on a platform with three tokens.* A loopback
> node whose platform entry has `avg_blocktime` 0.45; three tokens, a maker
> order of two of them; the order loop's re-check every 2 seconds, a poll of
> the balance watch every 30 seconds, a transfer of one token every 5
> minutes, one simulated hour. The counts that `node_status` shows, summed
> over the platform and its tokens:
>
> | Case | `eth_call` (of it `aggregate3`) | `eth_getBalance` | `eth_gasPrice` | `eth_getCode` | All |
> |---|---|---|---|---|---|
> | Before this change (T35.78) | 234 (0) | 57 | 11 | 0 | 302 |
> | Address and code | 60 (60) | 0 | 11 | 1 | 72 |
> | No address | 234 (0) | 57 | 11 | 0 | 302 |
> | Address without code | 234 (0) | 57 | 11 | 1 | 303 |
> | Failing inner call | 120 (60) | 0 | 11 | 1 | 132 |
>
> The same counts by caller:
>
> | Case | `balance_watch` | `order_check` | All |
> |---|---|---|---|
> | Before this change (T35.78) | 78 | 224 | 302 |
> | Address and code | 39 | 33 | 72 |
> | No address | 78 | 224 | 302 |
> | Address without code | 78 | 225 | 303 |
> | Failing inner call | 78 | 54 | 132 |
>
> With the address and code, the balance and allowance reads fall from 291
> to 60 grouped calls, under `balance_watch` (39) and `order_check` (21);
> `order_check` keeps its 11 `eth_gasPrice` and the one code check. Without
> the address, the one watch per platform reads what the watches of the
> single coins read. With the failing inner call, the failing token is read
> alone (60 `eth_call`) and the group goes on for the others. A transfer is
> seen when the entry's lifetime ends. The test asserts bounds on these
> counts, not the exact numbers. The counts were measured again with the
> lifetime keys of item 8 and the fresh read of item 9 built, with neither
> in use: they are the same.
>
> T35.90 *The lifetime in seconds or blocks.* Nothing set gives 60
> seconds, the times of today. For each unit the coin's entry wins over the
> node's key, and a token's own entry over its platform's, whose
> `avg_blocktime` counts the blocks; the node's keys apply to every coin of a
> platform whose entries carry none. 100 blocks of 3 seconds keep a balance
> 300 seconds, read grouped or single, and an allowance comes with the group.
> Blocks give at least 60 and at most 900 seconds, also for a huge product,
> and 60 without a usable `avg_blocktime`; 400 blocks of 0.45 seconds give
> 180. Of two set values the shorter wins in both directions, also a node
> value against an entry value; 1000 blocks of 0.45 seconds give 450, not the
> default 60. 0 seconds, of the entry or of the node, is no cache whatever
> the blocks say. The settle time is capped at the resolved lifetime. A
> value of the wrong form names its key and not the value: at the entry it
> fails the activation of the platform coin and of a token, at the node the
> start.
>
> T35.91 *The fresh read of the group.* With the key and code, one fresh
> read sends one `aggregate3`, under `my_balance`, and the platform coin's
> balance, both tokens' balances and both allowances are then read from the
> cache; a second fresh read reads the group again. Without the key, or with
> no code, a fresh read is the coin's single read, and a changed single
> answer wakes the watch as a grouped one does. A group that reverts is
> tried once and the coin is read alone, also at the next fresh read; a
> failed inner call of the coin reads only that entry alone. Within the
> settle time a fresh read is single and stores nothing. The first fresh
> read, with nothing stored before, wakes the watch. A fresh read after an
> own broadcast, past the settle time, wakes the watch once, grouped or
> single; the entries it stored are then read from the cache, and the 5
> seconds between wakes hold here too. A changed amount of another token of
> the group wakes the watch once; an unchanged amount does not; a second
> change within 5 seconds of the wake does not wake it again, one at 5
> seconds does; a cached read that stores a changed amount does not. With
> the watch running and no pause ending, an unchanged fresh read leaves what
> the watch saw, and a changed one makes the watch poll and see the new
> balance, with no further request. After an own broadcast, the poll that a
> fresh read woke sends no request; it runs no balance handler for an
> unchanged balance and runs them once for a changed one.

R35.1.13 **Token-metadata reads (informative; Reloaded choice).** In both
reference rows the reads of an ERC-20 contract's `symbol` and `decimals`
(`get_token_info`, and the on-chain decimals read of R35.1.2 phase 5) do not
use R35.1.8: they pick one node -- the first whose most recent request did
not fail, else the first that answers a client-version probe within 30 s --
and issue the contract call to it with no further failover on that call.
Reloaded may route these reads through R35.1.8 instead, which is a strict
superset in tolerance and changes no wire shape. *Reloaded divergence
(D35.8 (iv)):* Reloaded does: both reads go through R35.1.8.

> **Logging and redaction in the reference (informative, both rows).** A
> per-node failure is logged at debug level naming the request's method; a
> cutoff is logged the same way. Nothing is redacted: a transport-class error
> text (cutoff at the lower layer, non-2xx status, undecodable body) carries
> the node's **full URL**, including any path segment or query string that
> embeds an API key, and so does the all-failed error of R35.1.11 when it is
> such a failure. These texts are not bound (binding scope, R36).

R35.1.14 **Host-only node naming (Reloaded; clean-room original; no switch).**
Every log line and every error text the EVM coin layer emits that names a
node shall render the node **host-only**: scheme, host and, when present,
port -- `https://rpc.example.org:8545` -- with the path, query, fragment and
userinfo stripped. A configured URL that cannot be parsed into a scheme and a
host is never echoed: it is named by a fixed placeholder, and a log line under
R35.1.16 adds its position in the list, as for Electrum servers and
lightwalletd endpoints (maintainer decision 2026-10-29, chapter 39 D39.11.m).
This covers at least: the activation-time node probe and
its per-node failure logs; the per-node failure and cutoff logs of R35.1.8 and
R35.1.10; the all-failed error of R35.1.11, which shall list the hosts tried
and nothing more of their URLs; the nonce and broadcast logs of R35.1.12; and
any lower-layer error text (HTTP client, TLS, DNS, WebSocket) that is embedded
in an emitted text -- a full URL arriving from a lower layer shall be replaced
by its host-only form before the text is logged or returned. The rule is not
limited to the transport module: an activation log that prints the URL it is
about to probe is in scope. The naming part of this rule applies to TRON node
URLs too (ch. 21 §21.9 R-N1); TRON requests do not go through the EVM
transport, so R35.1.8 -- R35.1.12 do not apply to them. This is a
deliberate divergence from the reference with **no opt-back switch**: node
access is not peer-visible and the change only improves operator security, so
by the second arm of the default-side rule (`docs/COMPAT_SWITCHES.md`) the
Reloaded form is the default, and an opt-in to print credentials would be an
opt-in to weaken security, which this repository's contributor rules bar
(precedent: D35.1). The divergence is to be recorded in
`docs/GLEEC_COMPATIBILITY.md` with "none -- no switch exists".

The same host-only rendering applies to the URLs of the EVM fee-estimation
services the coin layer contacts -- the `gas_station_url` of R35.1.1 and the
URL of the configured gas-API provider -- in every log line and error text
that names one, including lower-layer texts embedded in them, because such a
URL carries a provider API key just as a node URL does (Reloaded;
clean-room original; maintainer decision 2026-10-26; no switch, for the same
reason). This sentence binds only Reloaded's own texts and states nothing
about the reference's.

> **As built (Reloaded; 2026-11-07): one node.** The all-failed error of
> R35.1.11 for a transport with exactly one node -- a node reached on its own
> (R35.1.12) or a failover transport configured with a single node -- names
> that node's transport-class failure as `<host>: <failure>`, for example
> `https://rpc.example.org: HTTP 429 Too Many Requests`, without the "all EVM
> nodes failed:" prefix, because one node is not "all". With two or more nodes
> the text is unchanged. The JSON-RPC error form of R35.1.15 and the text of a
> request on which every node hit the cutoff keep their wording. The host-only
> naming and the scrubbing of this rule apply as before.

> **Pointer (2026-10-28).** The maintainer decision of 2026-10-26 extends
> host-only naming to every node family. The host-only form defined above is
> the form those rules use: TRON ([chapter 21](21-tron-integration.md) §21.9
> R-N1), Tendermint ([chapter 36](36-tendermint-v2-activation-rpcs.md)
> §36.5A), Electrum servers and the native UTXO daemon
> ([chapter 38](38-utxo-coin-maintenance-and-features.md) §38.6.9),
> lightwalletd ([chapter 39](39-zcash---z_coin-shielded-coin.md) §39.11.6),
> Solana ([chapter 40](40-solana-coin.md) §40.5A) and the Sia wallet daemon
> ([chapter 20](20-siacoin-integration.md) §20.8). R35.1.17 adds the rule on
> credentials in renderings, and the scope limit for the RPC wire dump that
> all of these rules share.

R35.1.15 **Naming the node that answered with a JSON-RPC error (Reloaded;
clean-room original).** When a node answers a request with a JSON-RPC error
object (R35.1.8 last bullet), the coin layer shall log one line at **warn**
level of the form `EVM RPC <host> answered <method> with error <code>:
<message>`, where `<host>` is the R35.1.14 host-only form, `<method>` the
JSON-RPC method string, and `<code>` / `<message>` the node's error code and
message. When a JSON-RPC error object is what reaches the caller under
R35.1.11, the error message returned to the caller shall end with
` (node <host>)` naming the node whose error it is, so that a revert reported
by one of several nodes can be attributed. The appended fragment is part of
the human-readable message only; it changes no `error_type`, `error_data`
shape or HTTP status.

R35.1.16 **Coin and list position in node log lines (Reloaded; clean-room
original; maintainer instruction 2026-10-28).** Every log line of the
R35.1.14 scope that names an EVM node shall also say which coin's node it is
and where that node stands in the coin's list:

1. **Coin.** The line starts with `[<ticker>]`, the ticker of the coin whose
   activation request supplied the node list (`nodes` of the v2 route, `urls`
   of the legacy `enable` route). An ERC-20 token activated on its platform
   has no node list of its own: a line about a request it makes names the
   platform, because the platform's list is the one the node belongs to.
2. **Position.** Right after the host-only form of R35.1.14 the line carries
   ` (node <i> of <n>)`, where `<n>` is the length of that list and `<i>` the
   node's 1-based position in it **as the request gave it**, not its place in
   the order drawn at activation (R35.1.7) or in the current rotation
   (R35.1.9). Two nodes on one host with different paths, which R35.1.14
   renders alike, are told apart by their positions.

This covers the activation-time probe's per-node lines, the per-node failure
and cutoff lines of R35.1.8 and R35.1.10, the warn line of R35.1.15 and the
per-node lines of the nonce gathering and the broadcast of R35.1.12; a
per-node line of R35.1.12 that so far named no node shall name it in this
form. Examples:

- `[ETC] Couldn't get client version for node https://rpc.example.org (node 2 of 4), <reason>`
- `[ETC] EVM RPC https://rpc.example.org (node 2 of 4) answered <method> with error <code>: <message>`

The rule binds log lines only. The texts returned to a caller -- the
all-failed error of R35.1.11 and the ` (node <host>)` suffix of R35.1.15 --
are unchanged, because the request that receives them already names the
coin. The RPC wire dump, which has its own switch, is outside this rule.
TRON, which is off in this beta, is not bound by it; where TRON code shares
the EVM transport, its lines take the same form. A log line is not
peer-visible and no wire shape changes, so no switch exists, for the reason
given in R35.1.14.

> **Status note (2026-12-11, Reloaded-original, clean side; maintainer
> decisions of 2026-12-11 and 2026-12-12).** The broadcast of R35.1.12 step
> 2 now has a per-node line of its own, in the form of this rule; the status
> note of 2026-12-11 after R35.1.12 gives its text and its levels. For that
> one request the warn line of R35.1.15 is written at debug, because the
> line of the broadcast names the same node, code and message together with
> the transaction. The same holds for the `eth_getLogs` requests that
> follow the first refused one when a node asked on its own goes down to a
> smaller block range, and for the single-block request that tries a
> skipped node again ([chapter 17](17-swap-v2-evm-path.md), status note of
> 2026-12-11 after R17.8.2, item 4): the first refused request keeps the
> warn line, and the node's skip has a warn line of its own. When one of
> those requests is answered with an error that is no refusal of the block
> range, the log read writes the warn line of R35.1.15 itself, with the
> same text, so such an error is still warned about. Every other request
> keeps the warn line of R35.1.15. No existing sentence is changed.

> **Closed divergence (2026-10-26).** The gaps described below are closed:
> Reloaded now follows R35.1.8 -- R35.1.12 and R35.1.14 -- R35.1.15, with the
> D35.8 choices and the two Reloaded notes of this section. It also bounds a
> node exchange that the cutoff abandons, so the abandoned exchange no longer
> stays open in the background. The paragraph that follows records the
> behavior before the fix.
>
> **Reloaded divergence (2026-10-26, before the fix).** Reloaded put the node
> list into random order once at activation (R35.1.7 -- parity) and probed
> each node with a client-version request before use (R35.1.6, the documented
> `Transport` case). Thereafter it diverged from R35.1.8 -- R35.1.11: on every
> request the nodes are tried in a **fixed** order with no rotation on
> success; the **first success (2xx) body is accepted even when it carries a
> JSON-RPC error object**, so a node that reverts or rejects is never failed
> over; each node attempt is allowed **60 s**; and when every node fails the
> error text returned to the caller lists every node's **full URL** with its
> failure, as does the activation probe's per-node log. The signed-transaction
> send asks every node for the pending nonce as R35.1.12 step 1 does, with the
> same six rounds when no node answers, but it accepts a round only when
> every node that answered reports the **same** nonce; while they disagree it
> logs the two extremes and asks again every second without a bound, so one
> lagging node holds the send indefinitely instead of the highest nonce
> winning. It then broadcasts through the same fixed-order path instead of
> concurrently to the highest-nonce nodes (step 2). The shuffle and the probe
> were already in place.

> **Code-quality finding (informative; source: this repository, trigger:
> contradiction between a comment and the code it documents).** The module
> comment of Reloaded's multi-URL EVM transport states that its error strings
> never carry RPC URLs, while the all-failed error that module builds embeds
> every configured URL together with that node's failure text. R35.1.14
> resolves the contradiction in favor of the comment, and the rewritten
> module now keeps to it.

R35.1.17 **Credentials are never rendered (Reloaded; clean-room original;
maintainer decision 2026-10-26; no switch).** No rendering of a value shall
print a credential. A rendering is the value's debug form, its display form,
and any log line, error text or status message built from either. A credential
is:

- a password, API key or token held in a configuration value, a client or a
  node entry;
- the value of an HTTP `Authorization` header, or of any other request header
  that the configuration supplies;
- the userinfo, path, query or fragment of a node URL or a service URL.

A URL inside a rendering appears in the host-only form of R35.1.14. A
rendering may say that a secret is set (for example `password: <set>`), but it
shall show no part of it. The rule binds every type that holds such a value --
a transport, a node entry, an activation request, a configuration object --
whether or not anything renders that type today. It covers a type defined by a
dependency as soon as Reloaded renders that type or a value that contains it.
For the EVM coin layer this means the node list, the transport that holds it,
and the fee-estimation service URLs of R35.1.14's second paragraph.

*Scope shared with R35.1.14 and the rules that point to it.* These rules do
not govern the RPC wire dump (`docs/DEV_BUILD.md` §4.1). The dump is a
debugging build feature, off by default, and keeps its own secrets switch
(`MM2_RPC_WIRE_DUMP_SECRETS`); what it redacts is that feature's own
contract (maintainer decision 2026-10-26). No other output is exempt.

*Wire dump, headers and API keys (status note 2026-11-17).* In the dump's
redacted mode a member named `headers` (letter case ignored) is redacted as a
whole, whatever it contains, and a member whose name contains `api-key` or
`authorization` (letter case ignored) is redacted like the members whose names
already contain `api_key`, `token` or `secret`. This covers the request headers
and API key of a Tron node entry ([Chapter 21](21-tron-integration.md) R-N9).
Nothing else of the dump changes, and `MM2_RPC_WIRE_DUMP_SECRETS=1` still shows
everything. The sentences above are left as written.

*URLs in the redacted wire dump (maintainer decision 2026-10-28, D35.10).* In
the dump's redacted mode, the default whenever the dump is on, every URL with
a scheme and a host inside a dumped string value -- a whole value or a URL
inside a longer text -- shall keep its scheme, host and port. Its userinfo,
path, query and fragment shall each be replaced by the fixed marker
`<redacted>`, so the dump still shows which of these parts the URL had. A path
of `/` alone is kept. Nothing else in the dump changes for this rule: every
other member, such as the coin ticker, the method, amounts and flags, is
dumped as before, and so is a server address without a scheme (an Electrum
`host:port`). With `MM2_RPC_WIRE_DUMP_SECRETS=1` the dump shows URLs in full.

The divergence has no opt-back switch, for the reason R35.1.14 gives: it
reaches no peer and only protects the operator's credentials, so by the
second arm of the default-side rule (`docs/COMPAT_SWITCHES.md`) the Reloaded
form is the default, and an opt-in to print credentials would be an opt-in to
weaken security. It is recorded in `docs/GLEEC_COMPATIBILITY.md` with
"none -- no switch exists".

> **Status (2026-10-28).** Implemented. The EVM transport, its node entries,
> the activation request and the fee-service URLs have debug forms that show
> URLs host-only and secrets as set (T35.36). The RPC wire dump marks the
> removed URL parts in its redacted mode (T35.35).
>
> *Shared HTTP driver (2026-10-29, PR #165).* An HTTP request that finishes
> after its caller has stopped waiting is logged once, at the normal level. The
> line names the host-only form of the request URL and how the request ended:
> its own time bound was reached, an answer arrived and was discarded, or it
> failed. A failure is named only by its kind, never by its error text,
> because the transport's error text carries the full URL. The line used to
> name nothing. This was the usual trace of an EVM node that hit the failover
> cutoff, since the transport's own line for that attempt is at debug level.
> Since D35.11 the line appears for such a node only when the request ended,
> or was dropped, while the node's exchange was still being kept.
> The `mm2_net` tests check the line for a URL carrying userinfo, a key in the
> path and a token in the query.
>
> *Errors of the shared HTTP layer (2026-10-29, PR #165).* Every error the
> shared HTTP layer (`mm2_net`) builds names its request URL in the host-only
> form, on the native and the wasm target. Every text built from such an error
> follows, as does every error type that copies it: NFT providers, the swap
> aggregator API, the market-maker price service, the Telegram notifier, the
> gRPC-web client, Tendermint RPC on wasm and the gas station. An error text a
> lower layer produces for the request has the URL removed as well. Before,
> such errors rendered the full URL, path and query included. The Telegram
> notifier's URL carries its bot token, though no caller shows its errors
> today. The tests use a URL carrying userinfo, a key in the path and a token
> in the query, plus a Telegram-shaped URL.
>
> *Other spellings of the URL (2026-11-03, PR #218).* A lower layer may repeat
> the request URL in another spelling than the configured one; a browser does.
> Such copies are now covered as well. The userinfo and the path-and-query are
> also removed in their percent-encoded spelling, in either hex case and in any
> mix of encoded and literal characters. Every `http`, `https`, `ws` or `wss`
> URL in the text whose host equals the node's host, in any letter case, is
> replaced by its own host-only form: the scheme, host and port as the lower
> layer wrote them. A default port added or dropped and a trailing slash are
> therefore covered too. If such a URL has no usable host-only form, the node's
> configured one is used. Sentence punctuation after the URL (`.`, `:`, `!`,
> `?`) stays in the text, and a URL of another host is kept. `mm2_net` now also
> builds on its own for `wasm32-unknown-unknown`; it lacked five `web-sys`
> features. The `mm2_net` tests cover each spelling. The wasm-target test
> compiles but has not run, because the build host has no browser driver.

R35.1.18 **Request headers of an EVM node, and request headers by host
(Reloaded; clean-room original; maintainer decisions of 2026-12-23; no
switch).** Some node providers take an API key in a request header. This rule
lets a node entry carry request headers, as a TRON node entry already can
([chapter 21](21-tron-integration.md) R-N9), and adds one `MM2.json` setting
that gives headers to every node of one host. A key in the path or query of a
node URL keeps working as before. No other form, such as a key in the request
body, is added.

1. *A node's own headers.* An entry of the `nodes` list of an EVM platform
   coin (R35.1.1), on every activation route that takes that list, may carry
   `headers`: an object whose members are header names, each with a string
   value. The members of an absent `headers`, of `null` and of an empty
   object are none. Every name MUST be a valid HTTP header name and every
   value a valid HTTP header value. The names `Host`, `Content-Length`,
   `Transfer-Encoding` and `Connection` (letter case ignored) describe the
   request itself and are refused like an invalid name; this holds for every
   headers object of this rule and for the `headers` of a TRON node entry
   (R-N9). Otherwise, and when `headers` or a value
   has another type, the activation is refused before any node is asked. The
   error names the node by its list position and host-only form (R35.1.14),
   and repeats no header name or value. The legacy `enable` method takes its
   nodes as plain URL strings, so its nodes have no own headers; `node_headers`
   (item 4) applies to them as to any other EVM node. The own headers of a
   node whose URL is `http` are sent too, unencrypted; operator documentation
   advises `https` for a node with headers.
2. *Where the headers go.* The headers of an entry go with every HTTP request
   to that node, whatever reads it: the requests through the coin's failover
   transport, the direct requests of the node checks, and any other request
   to the node's URL. They go to no other node, also not to another node of
   the same host. A `Content-Type` header among them is replaced by the one
   the request needs.
3. *No redirect.* A request that carries a header from this rule never
   follows a redirect, so the header cannot reach another URL. On the native
   build the shared HTTP client follows no redirect. On the browser build the
   request is made with manual redirect handling: a redirect answer is a
   failed attempt at that node, and the failover moves on as for any other
   failed attempt.
4. *`node_headers`.* The optional top-level `MM2.json` key `node_headers` is
   an object whose members are host names, each with a headers object of
   the form of item 1. A host name is a bare host: a DNS name or an IP
   address, with no scheme, port, path or userinfo. The headers of a host go
   to a node when the node URL's scheme is `https` and the URL's host equals
   that host name exactly, letter case ignored. The port does not matter.
   A prefix, suffix, subdomain or substring never matches, and neither does
   the userinfo of a URL. A node whose URL is `http` gets nothing from
   `node_headers`; the headers of its own entry still go with its requests.
   For each header name (letter case ignored), a header of the node's own
   entry wins over the same name from `node_headers`.
5. *Which nodes.* `node_headers` applies to the nodes of an EVM platform coin
   and to the nodes of a TRON platform coin. For a TRON node the order is: a
   header of the node's own entry, then `node_headers`, then `tron_api_key`
   (R-N9), which still goes only to the TronGrid hosts of R-N9 and only when
   neither of the first two sets `TRON-PRO-API-KEY`. A TronGrid node that gets
   `TRON-PRO-API-KEY` from `node_headers` counts as keyed wherever chapter 21
   asks whether a node carries that header. No other coin family reads
   `node_headers`.
6. *An invalid setting.* When `node_headers` is not an object, a host name is
   not a bare host, or a headers object breaks item 1, the activation of an
   EVM or TRON platform coin is refused. The error names `node_headers` only,
   and repeats no host name, header name or value. Other coin families
   start as before.
7. *Secrets.* The headers of both sources are credentials under R35.1.17. No
   log line, error text, RPC answer or debug output shows a header name or
   value from them; a debug form says `headers: <set>` and
   `node_headers: <set>`. A node is named in the host-only form of R35.1.14.
   No peer sees the headers.
8. *Browser build.* Before a request, a browser asks the provider in a CORS
   preflight which request headers the page may send. On the browser build a
   node with headers therefore works only when its provider allows those
   headers from the page's origin. Otherwise the node fails like a node that
   does not answer.
9. *Agreement.* A header does not change how nodes count for the agreement
   between hosts: two hosts of one provider are still one operator.

A reference client never sends either form, and GLEEC KDF ignores both. An
additive input that changes nothing for a request without it needs no switch
(the second arm of the default-side rule, `docs/COMPAT_SWITCHES.md`).

> T35.63 *A node's own headers.* An entry with headers activates. A scripted
> sender sees the headers on every request to that node: through the
> failover, and on the direct request of a node check. A second node of the
> same host and a node of another host get none. A `Content-Type` among them
> is replaced. An invalid name, each of the four request names of item 1 in
> any letter case (also in `node_headers` and in a TRON node entry), an
> invalid value, a value that is not a string and a `headers` that is not an
> object each refuse the activation. The
> error names the position and the host, and contains no header name or value.
>
> T35.64 *`node_headers`.* The headers of a host go to an `https` node of that
> host in any letter case and on any port. They go neither to an `http` node
> of that host nor to a node whose host only ends with, starts with or
> contains the host name, nor to a URL whose userinfo carries it. A node's own
> header wins per name and the other names of the host are added. A setting
> that is not an object, a host name with a scheme, port or path, and an
> invalid header each refuse the activation of an EVM coin. The error names
> `node_headers` only.
>
> T35.65 *TRON order.* For a TronGrid node over `https`: a node's own
> `TRON-PRO-API-KEY` wins over `node_headers`, which wins over
> `tron_api_key`. A TronGrid node keyed only through `node_headers` counts
> as keyed. A non-TronGrid TRON host listed in `node_headers` gets its
> headers, and no `tron_api_key`.
>
> T35.66 *Secrets and redirects.* With headers from both sources, the debug
> forms of the node entry, the transport and the configuration show `<set>`.
> These texts contain no header name or value: an error answer of the node, a
> timeout, a refused activation and the error after every node failed. The
> browser-build request of a node with headers is built with manual redirect
> handling.

---

## 35.2 `enable_erc20` -- single token on an active platform (and `enable_nft`)

R35.2.1 The public RPC `enable_erc20` shall activate a single ERC-20 token
against an already-active EVM platform coin. Its `params` shall carry:

| Field | JSON type | Required / default | Basis | Effect |
| --- | --- | --- | --- | --- |
| `ticker` | string | required | D | Token ticker. |
| `activation_params` | object | required (may be `{}`) | D/G | Per-token parameters. Absent → `InvalidRequest` (G). |
| `activation_params.required_confirmations` | integer | default: token config value, else the platform's effective value | D | Swap confirmations for the token. |
| `protocol` | coin-protocol object (§35.5) | optional | G | Inline protocol for a custom token (R35.2.7). |

R35.2.2 Token construction: the platform binding and contract address come from
the token's config protocol (or the inline `protocol`); `decimals` comes from the
token config and, when the config lacks it or declares `0`, is read from the
contract on-chain over the platform's nodes. The configured `contract_address`
must be a 0x-prefixed address in exact EIP-55 checksummed form.

R35.2.3 The success `result` shall carry:

| Field | JSON type | Content | Basis |
| --- | --- | --- | --- |
| `balances` | object (map) | address → BalanceInfo `{spendable, unspendable}` of the token. On a single-address platform: exactly one entry, the platform's wallet address. On an HD platform: one entry per known address of the platform's HD wallet (the same addresses the `task::enable_erc20` report lists), see R35.2.5 | D |
| `platform_coin` | string | the platform ticker | D |
| `token_contract_address` | string | the token contract address, 0x-prefixed **lower-case** hex | D |
| `required_confirmations` | integer | the token's effective swap confirmations | D |

There is no `get_balances` option on this method; the balance is always read.

In HD mode `balances` carries one entry per known address; the result object has no other shape change. The balance of every address is read before the call answers: unlike `task::enable_erc20` there is no task channel, so no progress is reported and a wallet with many addresses simply makes the caller wait.

> **Upstream divergence (informative).** `v3.0.0-beta` renders
> `token_contract_address` in EIP-55 checksummed (mixed-case) form;
> `v2.6.0-beta` and the public reference example use lower-case hex. The public
> example is uncontradicted and governs. For a TRC-20 token under a TRX platform
> the reference version renders the TRON base58 form (ch. 21).

R35.2.4 `enable_nft` is dispatched to the same single-token handler. The handler
selects the token kind from the resolved protocol: an ERC-20 (or TRC-20)
protocol takes the ERC-20 parameters above; an NFT protocol takes
`activation_params.provider` and returns `{nfts, platform_coin}` -- request and
result shapes, the provider descriptor, and the NFT activation behaviour are
bound by ch. 19 §19.6.2. The **wire error contract of `enable_nft` is the
single-token contract of R35.2.5**, with the NFT-specific failure mapping of
R35.2.8.

R35.2.5 The `error_type` set, failure mapping, `error_data` shape and HTTP status
of `enable_erc20` (and `enable_nft`) shall be exactly the following; all are
mmrpc-level.

| `error_type` | Failure class | `error_data` | HTTP | Basis |
| --- | --- | --- | --- | --- |
| `TokenIsAlreadyActivated` | `ticker` already active, or lost a concurrent registration race | string: the token ticker | 400 | D |
| `TokenConfigIsNotFound` | no config entry and no inline `protocol` | string: the token ticker | 400 | D |
| `TokenProtocolParseError` | token config `protocol` missing or unparseable | object `{ticker: string, error: string}` | 500 | G |
| `UnexpectedTokenProtocol` | protocol is not ERC-20 / TRC-20 / NFT, or the ERC-20 `contract_address` is not in exact EIP-55 form | object `{ticker: string, protocol: object}` | 400 | G |
| `CustomTokenError` | inline `protocol` rejected (R35.2.7) | externally tagged custom-token sub-error (R35.2.7) | 400 | G |
| `PlatformCoinIsNotActivated` | the platform named by the token protocol is not active | string: the **platform** ticker | 400 | D |
| `UnsupportedPlatformCoin` | the platform is active but is not an EVM platform coin | object `{platform_coin_ticker: string, token_ticker: string}` | 500 | G |
| `UnexpectedDerivationMethod` | the platform is HD-derived under the hardware policy; or, for `enable_nft`, any HD-derived platform (HD mode or hardware policy); the one-shot call needs a single address. For an ERC-20 token on a **software** HD platform (HD mode) this error is returned only when `erc20_hd_activation` is `false` (below) | the serialized derivation sub-error: the string `"ExpectedSingleAddress"` for this case | 500 | G |
| `Transport` | on-chain decimals read or token balance read got no usable answer from the nodes (R35.1.6 conditions); NFT provider unreachable | string | **500** | G |
| `InvalidPayload` | NFT provider rejected the request; an inventory entry lacks its contract type | string | 400 | G |
| `PrivKeyPolicyNotAllowed` | reserved (as R35.1.5) | string | 500 | G |
| `PlatformCoinMismatch` | reserved on this method | absent | 400 | G |
| `CouldNotFetchBalance` | reserved (balance failures are reported as `Transport`) | string | 500 | G |
| `InvalidConfig` | reserved | string | 500 | G |
| `Internal` | token kind and parameters disagree (an ERC-20 ticker with a well-formed `activation_params.provider`, an NFT ticker without a usable one); NFT chain unsupported; other unexpected failures | string | 500 | G |

> **Upstream divergence: `enable_erc20` on a software HD platform (HD mode only, not hardware policy).** The reference
> refuses an HD-derived platform on the one-shot ERC-20 call with
> `UnexpectedDerivationMethod`, so a client that only knows `enable_erc20`
> cannot add a token after startup in HD mode. Reloaded activates the token
> instead. A token is enabled on the enabled address of its platform
> (`activation_params.path_to_address`, when given, is only validated against
> that address and refused with `Internal` when it selects another), so the
> one-shot call has no ambiguity to resolve; it reports every known address
> in `balances` (R35.2.3) and registers exactly the coin `task::enable_erc20`
> registers. Single-address platforms, `enable_nft` and every other row above
> are unchanged.
>
> **Which half of the old guard survived.** The reference's guard covered two
> cases, HD mode and hardware policy. Only HD mode is lifted. A
> hardware-backed platform is still refused on the one-shot call, exactly as
> before (identical `error_type`, `error_data` and status), so there is nothing
> divergent to document for it: the task variant exists partly to provide
> `user_action`, the channel on which a hardware device confirms, and a
> one-shot call has none, so admitting a hardware platform would hang or fail
> obscurely. `erc20_hd_activation` has no effect on hardware platforms.
>
> **Per-setting documentation, `erc20_hd_activation`** (`MM2.json` boolean,
> default `true`; not acknowledgement-gated). Only an explicit `false`
> disables the HD support and restores the refusal described above, with the
> identical `error_type`, `error_data` and HTTP status; any other value, or
> its absence, leaves it on.
> **Compatibility:** for behaviour matching GLEEC KDF (and the upstream
> pre-divergence Komodo DeFi Framework), set this to `false`.

Note the deliberate difference from R35.1.5: `Transport` on this method is HTTP
**500**, not 502, and `TokenProtocolParseError` is 500 while
`UnexpectedTokenProtocol` and `CustomTokenError` are 400 (G).

R35.2.6 The checks of `enable_erc20` shall be applied in this order: already
active → config/protocol (or custom-token validation) → platform active →
platform is EVM → token construction (custom-token duplicate-activation check,
decimals) → single-address requirement → balance read → registration. A failure
shall leave the token unregistered and shall not register the token's info on
the platform.

R35.2.7 **Custom tokens (G).** When `protocol` is supplied (here, or on an
`erc20_tokens_requests` entry of §35.1), the token is activated from that
protocol instead of from the coins config, as a wallet-only coin. It is rejected
with `CustomTokenError` when: the ticker already exists in the coins config;
the contract address is already configured under another ticker on the same
platform; a token with the same platform and contract address is already active;
or the contract address cannot be parsed. The `error_data` of `CustomTokenError`
is the externally tagged sub-error:

| Case | `error_data` |
| --- | --- |
| ticker already in config | `{"DuplicateTickerInConfig": {"ticker_in_config": string}}` |
| contract already configured | `{"DuplicateContractInConfig": {"ticker_in_config": string}}` |
| same contract already active | `{"TokenWithSameContractAlreadyActivated": {"ticker": string, "contract_address": string}}` |
| unparseable contract address | `"InvalidTokenAddress"` |

> **Reloaded status (informative).** Implemented (kdf-reloaded/kdf#16): a
> custom token reports itself wallet-only on both activation routes, so order
> placement (`buy`, `sell`, `setprice`) rejects it like any other wallet-only
> coin. Tests assert that a custom token is wallet-only and a configured token
> is not, and that order placement rejects a wallet-only coin. Remaining: a few
> order-book read paths (trade preimage, best orders, order book and its depth
> and events) test wallet-only status by looking the ticker up in the coins
> configuration, which a custom token does not have; they do not place orders,
> so no swap can start, but they can list or price a custom-token pair.

R35.2.8 **`enable_nft` failure mapping (G).** Against the single-token table:
an NFT ticker with no config entry → `TokenConfigIsNotFound`; NFT pseudo-coin
already active → `TokenIsAlreadyActivated` (string, the NFT ticker); backing
platform not active → `PlatformCoinIsNotActivated` (string, the platform
ticker); backing platform not EVM → `UnsupportedPlatformCoin`; platform
HD-derived → `UnexpectedDerivationMethod`; unsupported chain → `Internal`;
`activation_params` without a usable `provider` (absent, an unknown provider
`type`, or a syntactically invalid `url`) → `Internal` (500), not a
request-parse failure; provider unreachable / non-success / unparseable → `Transport` (500); provider
rejected the request → `InvalidPayload`.

> **Reloaded status (informative).** Implemented on `fix/activation-api-parity`:
> custom tokens, the token-construction mapping, lower-case
> `token_contract_address`, the token-config confirmation fallback, token
> registration on the platform only after success, the full error set, and
> `enable_nft` served by the single-token handler; custom tokens are wallet-only
> (R35.2.7). Remaining: a provider rejection maps to `InvalidPayload` only for an
> indexer HTTP 400.

---

## 35.3 `task::enable_eth::{init,status,user_action,cancel}` -- task variant

R35.3.1 EVM platform activation shall also be exposed as the task family
`task::enable_eth::init`, `task::enable_eth::status`,
`task::enable_eth::user_action`, `task::enable_eth::cancel`.

- `init` `params`: exactly the `enable_eth_with_tokens` fields of R35.1.1, flat
  in `params`, plus the optional task-framework `client_id` (ch. 55 §55.2).
  `priv_key_policy` is the **object** of R35.1.4; the reference's task-page table
  types it as a string, but a string is a request-parse failure in the reference
  version (G). All signing policies are accepted, including `Trezor`.
- `init` success: `{"task_id": <integer>}`, returned before activation
  completes.
- `status` terminal success: the `enable_eth_with_tokens` result of R35.1.3,
  byte-for-byte (single-address or HD shape, `nfts_infos` always present), in
  `details` of `{"status":"Ok","details":...}`.
- `user_action` and `cancel`: ch. 55 §55.2.

R35.3.2 **Trezor path.** Under `priv_key_policy: {"type":"Trezor"}`:

- a hardware-wallet context must already exist (established by
  `task::init_trezor`, ch. 55); the coin config must declare its hardware coin
  name (`trezor_coin`) and a usable `derivation_path`;
- the address and account public key are read from the device; the platform is
  HD-derived and the terminal result is the HD shape of R35.1.3(b) for the
  account/address selected by `path_to_address`;
- device interaction surfaces through `status` as the in-progress and awaiting
  values of R35.3.3, and PIN / passphrase are supplied through
  `task::enable_eth::user_action` with
  `{"action_type":"TrezorPin","pin":"<pin-matrix response>"}` or
  `{"action_type":"TrezorPassphrase","passphrase":"<passphrase>"}` (shared
  hardware user-action contract, ch. 55 / ch. 50).

Failure mapping (status-level, G): no hardware-wallet context, a coin config
without hardware support, a device error, a device-interaction timeout, or a
user action of the wrong kind (a passphrase while a PIN is awaited, or the
reverse; `user_action` itself still answers `"success"`, ch. 55 R55.2.11) →
`Internal` (string); an unusable `derivation_path` → `InvalidPayload` (string).

R35.3.3 **In-progress and awaiting values.** `status` with
`"status":"InProgress"` carries `details` as one of the strings
`ActivatingCoin`, `RequestingWalletBalance`, `Finishing`,
`WaitingForTrezorToConnect`, `FollowHwDeviceInstructions` (D: the reference's
task page lists exactly these). The initial value is `ActivatingCoin`. A device
button/confirmation request is reported as `FollowHwDeviceInstructions`. With
`"status":"UserActionRequired"`, `details` is the string `EnterTrezorPin` or
`EnterTrezorPassphrase`. Clients shall treat any in-progress value as progress
and keep polling; the implementation may omit phases that do not apply
(the reference version reports only `ActivatingCoin` plus the hardware values
for this family). The framework imposes no activation deadline of its own (ch. 48
§48.3).

R35.3.4 (Moved.) The single-token task family is specified in §35.3A.

R35.3.5 **Error placement (G).**

| Placement | `error_type` | Condition | `error_data` | HTTP |
| --- | --- | --- | --- | --- |
| `init`, mmrpc-level | `InvalidRequest` | request-parse failure | string | 400 |
| `init`, mmrpc-level | `PlatformIsAlreadyActivated` | `ticker` already active when `init` is called | string: ticker | 400 |
| `init`, mmrpc-level | `Internal` | the task could not be created | string | 500 |
| `status`, task-level (`"status":"Error"`, full error object in `details`) | every row of R35.1.5 except `UnexpectedDeviceActivationPolicy` (`PlatformIsAlreadyActivated` here only for a registration race after `init`) | as R35.1.5 (including the backend mapping of R35.1.6 and the Trezor mapping of R35.3.2) | as R35.1.5 | the `status` response itself is HTTP 200 |
| `status` / `user_action` / `cancel`, mmrpc-level | task-framework errors | ch. 55 §55.2 | ch. 55 §55.2 | ch. 55 §55.2 |

In particular, platform config, protocol, node, token and NFT failures are
**not** reported synchronously by `init`; they appear as the task's terminal
error.

> **Public-docs erratum (informative).** The reference's task page lists
> `TaskTimedOut`, `CoinCreationError` and `HwError` as the possible terminal
> errors and describes a `details.result` wrapper; the reference version reports
> the platform discriminants of R35.1.5 directly in `details` (hardware failures
> as `Internal`), and never `CoinCreationError` or `HwError` for this family.

R35.3.6 The `task::enable_eth` family is delivered by the shared platform-coin
task-activation framework of [Chapter 48](48-platform-coin-task-activation.md),
whose unit of work is the activation of §35.1 (one activation path for one-shot
and task). Cancellation follows ch. 48 §48.7 and ch. 55 §55.2.

> **Reloaded status (informative).** Implemented on `fix/activation-api-parity`:
> the synchronous already-active check, the Trezor failure mapping to
> `Internal`, `FollowHwDeviceInstructions`, and the HD shape for the Trezor
> result. The §35.1 remaining deviations apply. A real Trezor flow is covered
> only by the emulator-gated tests.

---

## 35.3A `task::enable_erc20::{init,status,user_action,cancel}` -- token task variant

R35.3A.1 The task family `task::enable_erc20::init`, `::status`,
`::user_action`, `::cancel` shall exist on all targets as the task variant of
`enable_erc20`. It is delivered by the token-task substrate of
[Chapter 48](48-platform-coin-task-activation.md) (§48.11) and its framework
methods follow ch. 55 §55.2. (G for every rule of §35.3A: the public
reference names `task::enable_erc20::init` only in its changelog and documents
no request, result or error; the error catalogue lists its error enum by name.)

R35.3A.2 `init` `params`:

| Field | JSON type | Required / default | Effect |
| --- | --- | --- | --- |
| `ticker` | string | required | Token ticker. |
| `protocol` | coin-protocol object | optional | Custom token (R35.2.7). |
| `activation_params` | object | required (may be `{}`) | |
| `activation_params.required_confirmations` | integer | as R35.2.1 | |
| `activation_params.path_to_address` | object | default `{account_id:0, chain:"External", address_id:0}` | HD: enabled address of the token. |
| `activation_params.scan_policy` | string | default `scan_if_new_wallet` | HD scan policy. |
| `activation_params.min_addresses_number` | integer | optional | HD minimum addresses. |
| `client_id` | integer | optional (ch. 55 §55.2) | Task-event routing. |

`init` success: `{"task_id": <integer>}`.

R35.3A.3 `init` mmrpc-level errors (checked before the task is spawned, in this
order):

| `error_type` | Condition | `error_data` | HTTP |
| --- | --- | --- | --- |
| `InvalidRequest` | request-parse failure | string | 400 |
| `TokenIsAlreadyActivated` | `ticker` already active | **object** `{ticker: string}` | 400 |
| `TokenConfigIsNotFound` | no config and no inline `protocol` | string: ticker | 400 |
| `TokenProtocolParseError` | config protocol missing/unparseable | object `{ticker, error}` | **400** |
| `UnexpectedTokenProtocol` | not an ERC-20 (or TRC-20) protocol, or contract address not in exact EIP-55 form | object `{ticker, protocol}` | 400 |
| `CustomTokenError` | inline `protocol` rejected | as R35.2.7 | 400 |
| `PlatformCoinIsNotActivated` | platform not active | string: platform ticker | 400 |
| `UnsupportedPlatformCoin` | platform active but not EVM | object `{platform_coin_ticker, token_ticker}` | 500 |
| `Internal` | task could not be created | string | 500 |

Note that this family's already-activated `error_data` is an object, unlike the
string of the one-shot method, and its protocol-parse status is 400, unlike the
500 of the one-shot method.

R35.3A.4 In-progress values (strings): `ActivatingCoin` (initial),
`RequestingWalletBalance`, `Finishing`, `WaitingForTrezorToConnect`,
`FollowHwDeviceInstructions`; awaiting values `EnterTrezorPin`,
`EnterTrezorPassphrase`, answered through `user_action` with the hardware
user-action payloads of R35.3.2. The hardware values occur only when the
platform was activated under the `Trezor` policy.

R35.3A.5 Terminal success `details`:

| Field | JSON type | Content |
| --- | --- | --- |
| `ticker` | string | the token ticker |
| `platform_coin` | string | the platform ticker |
| `token_contract_address` | string | contract address in EIP-55 checksummed form (TRON base58 under TRX) |
| `current_block` | integer | current chain height |
| `required_confirmations` | integer | effective swap confirmations |
| `wallet_balance` | object | `{"wallet_type":"Iguana","address":string,"balance":{<token ticker>: BalanceInfo}}` for a single-address platform, or the HD report of R35.1.3(b) whose balance maps contain the token ticker only |

Unlike the one-shot `enable_erc20`, this family works on an HD-derived platform.

R35.3A.6 Terminal (status-level) errors:

| `error_type` | Condition | `error_data` |
| --- | --- | --- |
| `Transport` | on-chain decimals read or chain-height read got no usable answer (R35.1.6 conditions); also an invalid-payload class failure during token construction | string |
| `CouldNotFetchBalance` | balance enumeration got no usable answer | string |
| `HwError` | the platform uses the `Trezor` policy but no hardware-wallet context is available | string: the hardware error variant name (e.g. `"NotInitialized"`) |
| `TaskTimedOut` | framework-originated timeout | object `{duration: {secs, nanos}}` |
| `TokenIsAlreadyActivated` | lost a concurrent registration race | object `{ticker}` |
| `CustomTokenError` | custom-token duplicate-activation check failed | as R35.2.7 |
| `PlatformCoinMismatch` | reserved | absent |
| `Internal` | derivation or signing-policy mismatch, HD address derivation or account-creation failure, device-interaction failure, a user action of the wrong kind, other unexpected failures | string |

The `status` response carrying a terminal error is HTTP 200; the error object
sits directly in `details` (ch. 55 §55.2).

R35.3A.7 `cancel` of an in-flight token task shall undo that task's own
registration: if the cancelled task had already registered the token when
cancellation is processed, the token is removed again; a token registered by
another activation stays (ch. 55 §55.2 for the wire contract, R55.5.8 for the
scope of the cleanup).

> **Reloaded status (informative).** Routed on `fix/activation-api-parity` on
> every target, with its own registry and the full contract of §35.3A; see
> Chapter 48 §48.11 for the substrate's remaining limits.

*Pointer (2026-12-17).* Under chapter 55, status note of 2026-12-17 after
R55.2.16, a cancelled token task has not registered its token, and a `cancel`
that comes once the task is registering it is refused with `TaskFinished`. The
case of R35.3A.7 that the cancelled task had already registered the token
therefore no longer occurs, and nothing is removed. This pointer binds nothing
of its own.

---

## 35.4 `get_token_info` -- on-chain ERC-20 contract info

R35.4.1 The public RPC `get_token_info` shall, given a token's coin-protocol
descriptor naming its platform and contract address, return that contract's
on-chain information. Its `params` shall carry a single `protocol` object in the
coin-protocol shape of R35.5 selecting the token's platform and contract address.

R35.4.2 The platform coin named by the protocol must already be active; the call
queries the contract over the platform's EVM JSON-RPC client (ERC-20 ABI calls).

R35.4.3 The success `result` shall carry:
- an optional `config_ticker` -- the ticker under which this contract is known in
  coin configuration, when one is configured (omitted otherwise); and
- a tagged token-info object (tag field `type` with value `ERC20`, payload field
  `info`) whose `info` carries the contract's on-chain `symbol` (string) and
  `decimals` (integer).

R35.4.4 `error_type` discriminants and HTTP status shall include at least:

| `error_type` | HTTP status |
| --- | --- |
| `NoSuchCoin` | 404 |
| `UnsupportedTokenProtocol` | 400 |
| `InvalidRequest` | 400 |
| `RetrieveInfoError` | 500 |

A `protocol` that is not a token protocol, or whose platform is not an EVM
platform coin, shall be rejected as an invalid-request / unsupported-protocol
class error; a contract read that fails on-chain shall be a retrieve-info class
error.

---

## 35.5 Coin-protocol descriptor (dictated config contract)

R35.5.1 The `protocol` object used by `get_token_info` (and accepted as an
inline custom-token protocol by `enable_erc20`, `task::enable_erc20::init` and
`erc20_tokens_requests` entries) follows the project's public coin-protocol JSON
contract: a tagged object with tag field `type` and payload field
`protocol_data`. The EVM cases are:

```jsonc
// EVM platform coin protocol.
"protocol": { "type": "ETH",
              "protocol_data": { "chain_id": 1 } }

// ERC-20 token protocol.
"protocol": { "type": "ERC20",
              "protocol_data": { "platform": "ETH",
                                 "contract_address": "0x..." } }
```

The `ETH` / `ERC20` type strings, the `chain_id`, `platform`, and
`contract_address` field names, and the EVM chain id values are the dictated
public config contract; the Rust types that deserialise them are discretionary.
`chain_id` is a required integer for the EVM platform protocol (R35.1.2 phase 3).
A configured ERC-20 `contract_address` is accepted only in exact EIP-55
checksummed form (R35.1.5 `UnexpectedTokenProtocol`). The TRON cases (`TRX`,
`TRC20`) are bound by ch. 21; the NFT pseudo-coin case (`NFT`) by ch. 19 §19.13.

---

## 35.6 Swap gas-fee policy RPCs (EIP-1559 dictated semantics)

R35.6.1 The public RPC `get_swap_gas_fee_policy` shall read the swap gas-fee
policy currently in effect for a coin. Its `params` carry `coin` (string,
required). Its `result` is the policy value of R35.6.3.

R35.6.2 The public RPC `set_swap_gas_fee_policy` shall set the swap gas-fee policy
for a coin. Its `params` carry `coin` (string, required) and `swap_gas_fee_policy`
(the policy value of R35.6.3; optional, defaulting to the legacy policy). Its
`result` echoes the policy now in effect.

> **Naming (binding).** The method strings are exactly `get_swap_gas_fee_policy`
> and `set_swap_gas_fee_policy`, and the set-request field is exactly
> `swap_gas_fee_policy`. These are **not** `*_swap_transaction_fee_policy`.

R35.6.3 The policy is a published string enum over exactly four variants:
- `Legacy` -- pre-EIP-1559 single gas-price pricing (the built-in default, used when neither
  the activation parameter nor the coin configuration names a policy);
- `Low` -- low EIP-1559 priority-fee tier;
- `Medium` -- medium EIP-1559 priority-fee tier;
- `High` -- high EIP-1559 priority-fee tier.

The same enum is accepted as the optional `swap_gas_fee_policy` field of
`enable_eth_with_tokens` (R35.1.1), where it sets the coin's initial policy.

> **Initial policy and shipped configuration (informative).** A platform coin's
> initial policy is, in order: the `swap_gas_fee_policy` activation parameter, the
> `swap_gas_fee_policy` key of its coin-configuration entry, else `Legacy`; a
> token starts with its platform's policy. The legacy `enable` / `electrum` route
> resolves the policy the same way (R35.6.7, D35.6). The coins file the
> project ships sets `"Medium"` for ETH (chain 1), POL (137 — the entry
> formerly keyed as MATIC), AVAX (43114), ETH-ARB20 (42161), ETH-BASE (8453),
> XDAI (100) and MOVR (1285), and for nine further platform entries (snapshot
> of 2026-10-18: FLR, GLEEC, GLEECT, HYPE, MNT, MON, TAO, XDC, XPL) —
> sixteen in all; so on those coins, and on
> their tokens, swap transactions are EIP-1559 (type `0x02`) unless the operator
> overrides the policy at activation or with `set_swap_gas_fee_policy`; a coin
> without the key, such as BNB, stays untyped. `Legacy` being the default is
> therefore not a statement about what most EVM swaps emit. Platform activation
> logs one INFO line naming the effective policy and which of the three sources
> set it, and the effective cap on the emitted transaction type (D35.7) and its
> source, e.g. `MATIC: swap gas-fee policy Medium (source: coin config); max tx
> type 2 (source: coin config)`.

R35.6.4 These RPCs apply only to EVM-family coins (coins whose swaps price gas via
the EIP-1559 / legacy gas model). A request for a coin that does not support the
policy shall be rejected. *(Extended to Tendermint platform coins by R35.6.8, gated
text, passed the KDF Dirty Gate on 2026-11-08.)*

R35.6.5 `error_type` discriminants and HTTP status shall include at least:

| `error_type` | HTTP status |
| --- | --- |
| `NoSuchCoin` | 400 |
| `NotSupported` | 400 |

R35.6.6 The selected policy governs how the EVM coin prices gas for subsequent
swap transactions (legacy gas price vs. an EIP-1559 max-fee / max-priority-fee
pair at the chosen tier). The mapping from tier to concrete fee values is dictated
by EIP-1559 fee-history semantics ([Chapter 56](56-evm-eip1559-fee-estimation.md)
R1–R3; its R6 requires the gas-limit estimation request of a swap step to carry
the same tier pair the transaction is signed with), not by this chapter. Which serialized
transaction form each policy value produces, and which forms the project must
read as a consequence, are bound in §35.6A (R35.6A.17, R35.6A.2).

> **Where the policy is actually consulted (cross-reference).**
> [Chapter 57](57-evm-fee-inputs.md) R57.4.1 binds the consumer side of this
> rule: every swap-side fee figure — the flat trade fee, the sender-side and
> receiver-side preimages, and the DEX-fee preimage — must be computed from the
> fee form this policy resolves to, and ch. 57 records that reloaded currently
> computes all four from the legacy gas price unconditionally, never consulting
> the policy. So on the coins the shipped configuration sets to `"Medium"`
> (named in the note after R35.6.3), the policy is honoured for the swap
> transactions this chapter's §35.6A covers while the **fee figures quoted for
> those swaps** are still legacy-priced. That is a parity gap recorded in
> ch. 57, not a property of this chapter's contract. Withdrawals are separate
> again: they never consult the policy on either side (ch. 57 R57.7.2).

R35.6.7 **The initial policy does not depend on the activation route.** The
precedence of R35.6.3 -- activation-request parameter, else the
`swap_gas_fee_policy` key of the coin's own configuration entry (a token falling
back to its platform coin's entry), else the built-in `Legacy` default -- applies
to **every** activation route for an EVM platform coin: the legacy `enable` /
`electrum` route as much as the v2 one-shot and the task family. A coin whose
configuration names a policy therefore starts on that policy however it was
activated, and two coins activated through different routes from the same
configuration emit the same serialized swap-transaction form. The request
parameter exists on the legacy route too; its wire placement there is
[Chapter 55](55-coin-activation-wire-contract.md) R55.4.4.

> **Upstream divergence (informative) -- the policy request field is parsed
> leniently on the legacy route.** Both reference versions named in §35.6A's
> derivation record resolve the initial policy with the single precedence
> R35.6.7 states, applied identically on the legacy route and on the v2 and task
> routes; the reference shows **no split** by activation method. Reloaded
> resolves it the same way on every route (decision D35.6): a coin the shipped
> configuration puts on a non-legacy tier starts on that tier however it was
> activated, so the same coin activated through `enable` / `electrum` and through
> the v2 or task routes emits the same serialized swap-transaction form. The one
> remaining difference between the routes is how a *request-parameter* value that
> names none of the four variants is treated, and it is the specified behaviour
> on both sides: the v2 and task routes reject it as `InvalidRequest` (R35.1.1),
> while the legacy route ignores it and falls through to the configured or
> built-in policy (ch. 55 R55.4.4). The two parses are deliberately separate and
> MUST NOT be unified. The divergence history is confined to the *emitting*
> side: what a build will read is fixed independently of its policy and of the
> route that activated the coin (R35.6A.19).

> **Code-quality finding (informative) -- the policy was stored but not
> applied; now implemented.** The policy is accepted by
> `set_swap_gas_fee_policy`, held per coin, and echoed by
> `get_swap_gas_fee_policy`. It used to be that no transaction-construction path
> read it: the swap signing path resolved a single gas price and built the
> untyped legacy form unconditionally, so an operator who set `High` got exactly
> the pricing and the transaction form of `Legacy` while both RPCs reported
> `High`, and the RPC round-trip tests passed because they exercised only the
> store-and-echo behaviour. The swap signing path now reads the stored policy:
> `Legacy` keeps the single-gas-price legacy form (byte-identical to before);
> `Low`, `Medium` and `High` emit an EIP-1559 (type `0x02`) transaction whose
> `max_fee_per_gas` / `max_priority_fee_per_gas` are the matching tier of the
> EIP-1559 fee estimate of [Chapter 10](10-sse-streaming.md) (one tier
> definition shared with the fee-estimation RPC and stream). A failed estimate
> fails the send; it does not fall back to the legacy form. Tests construct and
> sign the transaction for each policy and assert the emitted form, the tier's
> fee fields, and a round trip through the project's own typed decoder. Resolved
> as D35.4. Not verified against a live network send.
> *(Trigger: a contradiction between two things read side by side while
> establishing §35.6A -- a stored policy with no reader in the path the rule
> says it governs. Finding is in this repository's own code, not in any
> reference material.)*

### 35.6.1 Tendermint extension of the fee-policy RPCs (gated text; passed the KDF Dirty Gate on 2026-11-08)

> **Provenance status: passed the KDF Dirty Gate on 2026-11-08, measure 0.03**
> (chapter 01 R40; attestation in the Provenance Footer). This subsection was
> written by the dirty-side specification author on 2026-11-08 (Spec Reader
> round 0.4.0-11) from the reference state `tendermint-priority-fee (as of
> 2025-07-24)` compared against its base `dev (as of 2025-07-18)`, with the
> released rows `v2.6.0-beta` and `v3.0.0-beta` read for the method names and
> the accepted coin families only (all rows of chapter 02 §2.15A), and from
> this repository's own tree. The reference state is an unmerged,
> never-approved draft that no released designation carries; the maintainer
> decided on 2026-11-08 (decision FN (a)) to include the feature.

> **Name history (behavior fact, for the parity decision).** At the draft
> row and its base the reference exposed this RPC pair under the method
> strings `get_swap_transaction_fee_policy` and
> `set_swap_transaction_fee_policy`, with the set-request member
> `swap_tx_fee_policy` and a **five**-value policy enum — `Unsupported`,
> `Internal`, `Low`, `Medium`, `High` — of which the draft maps `Low`,
> `Medium` and `High` to the low, average and high levels of a Tendermint
> coin and both `Unsupported` and `Internal` to its default price, with
> `Internal` as a Tendermint coin's initial value. At both released rows the
> pair carries the names and the four-value enum this section already binds
> (R35.6.1–R35.6.3) and accepts EVM platform coins **only**. No released
> reference therefore ever exposed a Tendermint arm under either naming, so
> Reloaded keeps the naming of R35.6.1–R35.6.3 and the only parity question
> is the mapping of R35.6.8 (D35.12).

R35.6.8 *Tendermint platform coins are accepted.* `get_swap_gas_fee_policy`
and `set_swap_gas_fee_policy` shall also accept a **Tendermint platform
coin** (`TENDERMINT` protocol, [Chapter 36](36-tendermint-v2-activation-rpcs.md)).
The policy value is the enum of R35.6.3, held per activated platform coin
in the same way as for an EVM coin, echoed by `set` and returned by `get`.
For a Tendermint coin the values mean, in the terms of chapter 36 R36.3.5
and [Chapter 18](18-tendermint-ibc-htlc.md) R18.6B.1 item 3:

| Policy value | Selected gas price for swap transactions |
| --- | --- |
| `Legacy` | the coin's default gas price (`gas_price` of `protocol_data`, else the built-in default) — the initial policy of every Tendermint coin |
| `Low` | position 0 (low) of `priority_gas_prices` |
| `Medium` | position 1 (average) of `priority_gas_prices` |
| `High` | position 2 (high) of `priority_gas_prices` |

A coin without `priority_gas_prices` selects its default gas price under
every value (chapter 36 R36.3.5 item 3) — see R35.6.9 item 2 for what the
RPCs then do. The initial policy is `Legacy`: no activation parameter and no
coin-configuration key sets a Tendermint coin's initial policy at the draft
row (unlike the EVM precedence of R35.6.7), and this section binds none
(D35.12 item (iii)). The policy governs the swap transactions and trade-fee
simulations listed in chapter 18 R18.6B.4 and **never** a withdraw, IBC or
staking transaction (chapter 18 R18.6B.1 items 1, 2 and 4). A Tendermint
**token** has no policy of its own: its swap transactions are priced by its
platform coin's policy (chapter 18 R18.6B.1, last sentence).

R35.6.9 *Error cases and non-cases.* Beyond R35.6.5:

1. a Tendermint **token** ticker on either RPC is `NotSupported` (HTTP 400),
   as at the draft row; the caller addresses the platform coin;
2. a Tendermint platform coin **without** `priority_gas_prices`: at the
   draft row both RPCs succeed and the stored policy has no observable
   effect. Reloaded's behavior is D35.12 item (i); until it is decided,
   `get` returns the stored value and `set` of a non-`Legacy` value shall be
   refused with `NotSupported` (HTTP 400), so that a caller is told the
   coin cannot honor a level rather than silently priced at the default —
   the recommended option;
3. an unknown coin is `NoSuchCoin` (400) and a policy string outside the
   four values is the request-parse failure of R35.1.1 (`InvalidRequest`),
   both as for an EVM coin;
4. every other coin family remains `NotSupported` (R35.6.4).

*Reloaded status (2026-11-09):* by the maintainer's decision of 2026-11-09
(D35.12 item (i), option (c)) Reloaded accepts `set` of any value on a
Tendermint platform coin without `priority_gas_prices`, stores it, returns it
from `get`, logs one warning that the coin cannot honor the level, and prices
at the default; the interim sentence of item 2 records the state before that
decision.

> **Reloaded status (informative; this repository's tree, 2026-11-08).**
> Reloaded's two RPCs resolve the ticker to an EVM coin and answer
> `NotSupported` for everything else, including a Tendermint platform coin;
> the Tendermint coin holds no policy and its swap transactions are priced
> at the default gas price (chapter 18 §18.6B, *Our side*). Implementing
> R35.6.8 adds a Tendermint arm to both RPCs and a per-coin policy slot;
> chapter 18 R18.6B.1 item 3 is the consumer.

T35.38 *Tendermint fee-policy round trip (R35.6.8, R35.6.9).* On an
activated Tendermint platform coin with `priority_gas_prices`:
`get_swap_gas_fee_policy` returns `Legacy`; `set_swap_gas_fee_policy` with
`High` returns `High` and `get` then returns `High`; a simulated dex-fee send
and create-HTLC in that state are priced at position 2 of the array
(chapter 18 T18.6B.1); a withdraw in the same state is priced at the default
price. On a Tendermint token ticker both RPCs answer HTTP 400
`NotSupported`. On a Tendermint platform coin without the array, `set` with
`Medium` answers HTTP 400 `NotSupported` and `get` returns `Legacy`
(R35.6.9 item 2, until D35.12 decides otherwise). *(Reloaded-original test
written to the gated rules.)*

*Reloaded status (2026-11-09):* by the maintainer's decision of 2026-11-09
(D35.12 item (i), option (c)) the last case is built as: `set` with `Medium`
returns `Medium`, `get` then returns `Medium`, one warning is logged, and a
simulated dex-fee send is priced at the default price; the sentence above
records the state before that decision.

> **As built (2026-11-09; R35.6.8, R35.6.9, T35.38).** A Tendermint platform coin
> holds a policy slot (`Legacy` at construction; no activation parameter or coins-file key sets it). Both RPCs
> resolve an EVM coin or a Tendermint platform coin; a Tendermint token ticker is `NotSupported`. The setter
> stores any of the four values; on a coin without `priority_gas_prices` it logs one warning for every value,
> `Legacy` included, and the coin prices at the default. The
> policy feeds only the swap branch of chapter 18 R18.6B.1 item 3.

---

## 35.6A Foreign-transaction byte-decoding contract (EIP-2718 dictated)

> **Dirty-side derivation record (sanitized).** This section was authored by the
> KDF Spec Reader under the chapter-01 two-team workflow. The transaction
> framing, payload layout, signing-hash construction, identifier construction and
> signature-parity rules it states are dictated by the public EIP-2718, EIP-2930,
> EIP-1559 and EIP-155 specifications and by keccak-256 / secp256k1 recovery; what
> was established through the workflow is the *acceptance set* the reference
> lineage applies to those forms, the error class a rejection takes, and the
> release designations at which the acceptance set changed. Reference versions:
> the GLEEC KDF release tags `v3.0.0-beta` (reference) and `v2.6.0-beta` (legacy
> cross-check), with earlier public release designations named in R35.6A.18 only
> as the version boundary. It carries only observable behaviour, the dictated
> wire forms, and behavioural findings; it carries no private implementation
> expression. **It passed the KDF Dirty Gate before clean-side implementation**,
> together with the §35.6 finding, the §35.7 paragraph, the acceptance criteria,
> §35.8B, §35.8C and this chapter's footer, and with the matching §17.5.1
> paragraph and footer item of [Chapter 17](17-swap-v2-evm-path.md). The edits
> made after that clearance were re-gated in a second pass, and the material a
> third Spec Reader pass added on 2026-10-16 (listed in §35.9's footer) was gated
> in a third. The *Clearance record* below records each of the three passes
> separately.

> **Clearance record (chapter 01 T1).** This material was gated in **three
> passes**, and each pass's extent, method and measure are recorded under its
> own heading below, carried forward in corpus-free terms. No pass stands in for
> another: each compared a different extent, so a later pass's elements do not
> replace an earlier one's, and a reader weighing a given section reads the pass
> that cleared it. The first pass cleared the three CRD files this work touches.
> The second re-gated the edits made after that clearance rather than accepting
> the assessment that they were mechanical; it covered five files -- the three
> CRD files plus the two operator-facing documents (`RELOADED_VS_GLEEC.md` and
> `docs/GLEEC_COMPATIBILITY.md`) the first pass had not seen -- and closed the
> gap the first pass had declared, by opening material that run could not. The
> third gated the third Spec Reader pass's additions, judged in the context of
> the whole chapter; on one axis its extent is narrower than the second's, as
> its own entry states. A further pass that gated only an earlier edit of this
> record, and took no forbidden-class input, is not counted among the three.
>
> *First pass.*
>
> - *Extent.* The EVM coin layer's decoding of a serialized transaction the
>   project did not construct, its reconstruction of a transaction from a node's
>   reply, its transaction-type model, the application of the per-coin swap
>   gas-fee policy, the derivation of fee details in transaction history, and
>   the swap-step paths that read a counterparty's serialized transaction.
>   Reference: the v3 development lineage as held locally, plus a confirmation
>   that the four published release designations this chapter names exist as
>   release tags of that lineage; the named releases were **not** each compared
>   separately. Quantity: one principal coin-layer file read in the relevant
>   regions and five further files searched for the same subject matter, six in
>   total.
> - *Method.* By reading, combined with mechanical token extraction over the
>   added lines only -- bracketed tokens, quoted literals, fenced blocks and
>   code-shaped bare words -- and targeted search over the compared material.
>   `tools/clean_room_gate.py` was not used: it measures source files, and the
>   candidate embeds no fenced code block.
> - *Measure.* 0.02 on the discretionary-expression basis, read against the
>   standard that dictated-interop and pinned-interface matches are excluded
>   from the measured set however dense they are, and that any genuine
>   discretionary expression fails regardless of the dictated content around
>   it. The figure is non-nil because three near-edge statements were each
>   examined on their own and found to carry no expression.
> - *Standing finding.* The tag-existence confirmation above was not repeated
>   by either later pass, and neither later pass disturbed it. It **stands**,
>   and it is what R35.6A.18's version boundary, D35.3's peer floor and this
>   chapter's footer locator rest on.
> - *Declared limit, retired.* That run could not open a third-party dependency
>   outside the compared material that carries part of the behaviour two of the
>   informative findings below describe, so those two findings were judged on
>   this section's own form rather than by comparison. The limit belonged to
>   that run only: the second pass compared the dependency, and the limit is
>   **not** live.
>
> *Second pass.*
>
> - *Extent.* The same subject matter as the first pass, against the same
>   lineage and with `v3.0.0-beta` and `v2.6.0-beta` as the named reference
>   points, again not compared release by release. Unlike the first pass, it
>   also compared the third-party dependency that carries the transaction-type
>   model and the two behaviours the informative findings below describe.
>   Quantity: three files of the principal implementation set -- one read in the
>   relevant regions, two consulted only for the dependency declaration -- and
>   four files of that dependency, read in the regions carrying type dispatch,
>   identifier derivation and the unsigned-signature convention; seven in total.
> - *Method.* By reading, combined with mechanical token extraction over the
>   added lines only, each extracted token put individually to the
>   forced-versus-free test, and targeted search over the compared material.
>   Every extracted token resolved to dictated or public contract: EIP-2718 type
>   bytes and RLP leading-byte markers, mmrpc error-envelope field names, public
>   RPC method strings and their serialized policy values, one trait method on
>   the relicensed base's own public surface, published release designations,
>   and paths inside this repository. The method strings and policy values were
>   checked against this repository's own source rather than assumed.
>   `tools/clean_room_gate.py` was not used, for the first pass's reason.
> - *Measure.* 0.02 on the same basis and standard, derived afresh in that pass
>   rather than inherited from the first. The non-nil figure records the
>   near-edge behavioural statements in the informative notes below and their
>   two operator-facing restatements; each was examined on its own and found to
>   carry behaviour and consequence rather than expression.
>
> *Third pass (2026-10-16).*
>
> - *Extent.* The subject matter of the third Spec Reader pass's additions and
>   the sections they bind: how an EVM coin's initial swap gas-fee policy is
>   resolved, and in what precedence between the activation request, the coin's
>   own configuration entry and the built-in default, on each of the legacy, v2
>   one-shot and task routes; the token case of that resolution and of the
>   per-coin cap on the highest transaction type the coin may send, including a
>   token's fallback to its platform coin's entry; where that cap is read, what
>   its absence means, and what happens at signing when a transaction exceeds
>   it; how a policy tier maps to fee values and so to the form a signed swap
>   transaction takes; the coin layer's byte-decode entry for a transaction the
>   project did not build, and whether it consults any coin state; the
>   reconstruction of a transaction from a node's reply and its type dispatch;
>   and, as context, the platform-coin-with-tokens and single-token activation
>   routes. Reference: the same lineage and the same two named reference points,
>   not compared release by release. Quantity: four files of the principal
>   implementation set, each read in the regions carrying that behaviour rather
>   than in full. **Narrower than the second pass on one axis:** this pass did
>   not re-open the third-party dependency the second pass compared. R35.6A.19's
>   statement that decoding is independent of coin state was checked at the coin
>   layer's own byte-decode entry, which this pass did compare, so that
>   statement was not left unexamined; the dependency itself was last compared
>   by the second pass.
> - *Method.* By reading, with the forced-versus-free test applied individually
>   to every token of the lines identified to the gate as new -- R35.6.7,
>   R35.6A.19, the two divergence notes after them, the acceptance criterion
>   citing R35.6A.19, D35.6, D35.7 and the D35.3 clause on the reference's typed emission -- and to
>   the rest of the chapter on a skim basis. Every token in the new lines
>   resolved to dictated or public contract: coin-configuration keys and their
>   value types, public RPC method strings with their request fields and
>   serialized enum values, EIP-2718 type bytes, published release designations,
>   public chain identifiers and tickers, one trait method on the relicensed
>   base's own public surface, and cross-references within this document set.
>   The one message string the chapter quotes was checked to match, and to be
>   attributed to, the public documentation rather than the compared material.
>   **Declared limitation:** mechanical text search over the compared material
>   was refused by the environment, so the gate navigated it by reading selected
>   regions directly. This pass's coverage is therefore region-based, not an
>   exhaustive search. `tools/clean_room_gate.py` was not used: the new material
>   embeds no fenced code block.
> - *Measure.* 0.02 on the same basis and standard, derived in this pass and
>   not inherited from either earlier one. The figure is non-nil because four
>   near-edge statements in the new material were each examined on their own
>   before being admitted: that emission is gated at two separate points, the
>   effective value of an absent configuration key, the mapping of two
>   configuration keys onto a named set of chains, and the statement that one
>   neighbouring configuration key is never read. Each carries behaviour, a
>   configuration-contract value or a consequence, not expression. The leak
>   report records no finding for the new lines or for any other line of the
>   chapter, so nothing failed even under the skim.

> **Why the chapter carries it.** §35.6 lets an operator put a coin on any of
> three EIP-1559 priority tiers. A peer that has done so signs its swap
> transactions as EIP-1559 envelopes, and every swap step in which we read that
> peer's bytes then depends on decoding one. A reader that handles only the
> untyped legacy form cannot complete a swap with such a peer at all, and the
> failure surfaces as an unreadable payload rather than as anything that names
> the cause. The contract below is therefore an interoperability requirement of
> the policy §35.6 already binds, not a separate feature.

### Where the contract applies

R35.6A.1 The contract binds **every** path that reads a serialized EVM
transaction the project did not itself construct. At minimum:

- the coin-layer byte-decode entry (`MarketCoinOps::tx_enum_from_bytes`);
- the V2 swap protocol's transaction parser and its preimage parser, including
  the EVM stand-in preimage that carries a serialized funding transaction
  ([Chapter 17](17-swap-v2-evm-path.md) §17.5.1);
- every V1 and V2 swap step that reads a counterparty's serialized dex-fee,
  payment, funding, spend or refund transaction before validating it, spending
  from it, refunding it, or searching for its spend -- including the watcher
  paths, which read the same bytes on behalf of a third party;
- the raw-transaction read RPC and the transaction-history fee computation,
  which reconstruct a transaction a node reported.

A decoder that serves one of these and not the others is not conformant: the
bytes reaching them come from the same counterparty.

### Accepted and rejected transaction forms

R35.6A.2 The following three forms MUST decode successfully:

| Form | Leading byte | Dictating specification |
| --- | --- | --- |
| Untyped legacy transaction | an RLP list header (`0xc0` or above) | EIP-155 (and pre-EIP-155 without the chain-id triplet) |
| Typed, access-list transaction | `0x01` | EIP-2930 |
| Typed, priority-fee transaction | `0x02` | EIP-1559 |

R35.6A.3 Every other value in the EIP-2718 reserved type range -- explicitly
including `0x03` (EIP-4844 blob transactions) and `0x04` (EIP-7702
authorization-list transactions), and also `0x00` and every unassigned value up
to `0x7f` -- MUST be rejected.

Rejecting `0x03` and `0x04` is **parity, not divergence.** The reference lineage
has no representation for a blob transaction or an authorization-list
transaction at either reference version named in the derivation record: its
transaction model admits exactly the three forms of R35.6A.2, and any other type
value is an input-decode failure. The refusal there is **explicit rather than
incidental** -- the lineage recognises an unsupported-type outcome as such,
rather than leaving the payload to fail some later check for an unrelated
reason -- so the behaviour is a decision in the reference and not an artefact of
one. Because both sides refuse, no opt-in compatibility switch is required for
these two types (contrast `docs/COMPAT_SWITCHES.md`, which governs behaviour
that departs from an applicable reference contract).

R35.6A.4 **Framing.** A typed transaction is the concatenation of a single type
byte and the RLP-encoded, signature-bearing payload for that type; it is
therefore *not* an RLP list at its outermost level, which is what distinguishes
it from a legacy transaction on the first byte alone. A decoder MUST dispatch on
that first byte before attempting any RLP list decode, and MUST NOT treat a
typed envelope's failure to be a list as a diagnosis of the payload.

### Identifier, serialization fidelity and sender

R35.6A.5 **Identifier.** The transaction identifier is the keccak-256 digest of
the complete serialized form as presented: for a typed transaction the whole
envelope *including* the type byte, for a legacy transaction the RLP list. The
digest MUST NOT be taken over the payload with the type byte stripped. This is
the identifier the chain, the counterparty and the reference lineage all use, so
it is the only value for which our swap state, our history records and our
reported `tx_hex` can agree with a peer's.

R35.6A.6 **Serialization fidelity.** Re-serializing a decoded foreign
transaction MUST reproduce, byte for byte, the bytes that were decoded. The
requirement is unconditional, and it is stronger than reassembling the fields in
the canonical order: a reassembly agrees with the input only when the input was
itself canonically encoded, and the one case where they diverge is exactly the
case in which a reported identifier would stop matching the reported bytes.

R35.6A.7 **Signed message and sender.** For a typed transaction the signed
message is the keccak-256 digest of the type byte followed by the RLP encoding
of the *unsigned* payload for that type -- the payload that carries the chain id
as its first element and the access list as its last, and that omits the three
signature elements. The signature's y-parity is the secp256k1 recovery
parameter, and the sender is the address derived from the recovered public key.
The EIP-155 transformation of the legacy signature's recovery byte MUST NOT be
applied to a typed transaction, and a legacy signing payload MUST NOT be
substituted for the typed one: either substitution yields a different digest and
therefore recovers a *different, wrong* sender while still succeeding, which is
the failure mode this rule exists to exclude.

R35.6A.8 A typed transaction whose signature parity is any value other than the
two the specification admits MUST be rejected at decode.

R35.6A.9 **Chain-id of a typed envelope.** A typed envelope carries its chain id
inside the signed payload, and a conformant decoder MAY expose it. Decoding MUST
NOT be conditioned on that chain id matching the active coin's chain: the
reference lineage applies no such check on this path, so rejecting a mismatch at
decode time would refuse input the reference accepts. Whether a chain-binding
check belongs at a swap-validation site is D35.2.

### Strictness required beyond the reference

The two rules in this subsection reject input the reference lineage accepts.
Both concern input that no chain can produce, and both exist because accepting
it would let a counterparty control a value we report as fact. They are
deliberate divergences carrying no opt-in switch (D35.1).

R35.6A.10 **Trailing bytes.** Input carrying any byte beyond the end of the one
transaction it encodes MUST be rejected, for both the legacy and the typed form.
An accepted suffix changes the identifier the project reports while leaving every
decoded field identical, which makes the identifier of a counterparty's
transaction malleable by that counterparty.

R35.6A.11 **All-zero signature on a typed transaction.** A typed transaction
whose two signature scalars are both zero MUST be rejected. It MUST NOT be
treated as an unsigned transaction and MUST NOT be attributed to the
all-ones placeholder sender that the pre-EIP-155 unsigned-transaction convention
defines. No typed transaction format has an unsigned on-the-wire form, so the
convention does not reach them; and a decode that *succeeds* and reports a
deterministic placeholder address as the sender is worse than one that fails,
because a caller comparing senders receives an answer rather than an error.

### Fee fields of a decoded foreign transaction

R35.6A.12 An EIP-1559 envelope carries **no gas price** -- it carries a maximum
fee per gas and a maximum priority fee per gas, both of which are caps and
neither of which is an amount paid. Both values MUST NOT be substituted for a
price anywhere in the project: neither may be reported as one, and neither may be
compared against one. An EIP-2930 envelope and a legacy transaction do each
carry a genuine gas price.

R35.6A.13 Where a price actually paid is needed for a decoded foreign
transaction -- the fee details of a transaction-history record are the case that
exists -- it MUST be taken from the chain: the receipt's effective gas price, or
the price the node reports for the transaction. It MUST NOT be taken from the
envelope's caps, and a missing value MUST NOT be reported as zero. Reporting a
cap as a fee overstates it; reporting zero understates it; both are wrong in a
field an operator reads as an amount.

### Transactions reconstructed from a node's reply

R35.6A.14 Where a transaction is reconstructed from a node's JSON-RPC
transaction object rather than from raw bytes, a typed transaction MUST be
reconstructed under its own type's rules -- the typed signing message of
R35.6A.7, the parity recovery parameter, that type's fee fields and its access
list -- and never through the legacy rules. Routing a typed transaction through
the legacy reconstruction produces a usable object with a wrong sender, and the
paths that consume it (transaction history, spend search, payment checks) have
no way to notice. A node-reported transaction type outside the accepted set of
R35.6A.2 MUST be rejected.

R35.6A.15 The identifier recomputed from the reconstructed envelope MUST be
compared against the identifier the node reported, and a disagreement MUST be
rejected rather than resolved in favour of either value. (The reference lineage
adopts the node-reported identifier without recomputing it; see the divergence
note below.)

### Error surface

R35.6A.16 A rejection under any rule of this section is an **input-decode
failure of the coin layer's existing byte-decode error class**. This section
introduces no new mmrpc `error_type` discriminant, no new `error_data` shape and
no new HTTP status, and the discriminant a caller observes MUST NOT depend on
*why* the payload was refused: an unsupported type, a malformed payload, a
trailing suffix and an unrecoverable signature all surface in the same class.
That matches the reference lineage, where an unsupported type byte and a
payload that is not a transaction at all reach the caller as the same decode
failure.

The human-readable text is not bound by this chapter (the *Binding scope (R36)*
note at the head of the chapter). Distinguishing the cases in that text is
therefore permitted, and is worth doing -- an unsupported-type refusal and a
corrupt-payload refusal are diagnosed very differently by an operator -- but it
carries no wire meaning and no caller may branch on it.

### Which form the project emits, and the peer-version floor

R35.6A.17 On the sending side the form follows the policy of R35.6.3: the
`Legacy` policy emits an untyped EIP-155 legacy transaction, and the `Low`,
`Medium` and `High` tiers emit an EIP-1559 (type `0x02`) transaction. The
project emits no EIP-2930 transaction; it must nevertheless *read* one
(R35.6A.2), because the reference lineage reads one and a third-party signer may
produce one.

> **Reloaded status.** Both sides are implemented. The *reading* side is
> described above. On the *emitting* side the swap signing path follows the
> policy: `Legacy` builds the untyped legacy form with a single gas price, and
> `Low` / `Medium` / `High` build and sign an EIP-1559 (type `0x02`) transaction
> with no access list (signing message `keccak256(0x02 || rlp(unsigned
> fields))`, y-parity signature, identifier = hash of the whole envelope). A
> typed transaction a remote wallet signs through the WalletConnect path
> ([Chapter 22](22-walletconnect-v2.md)) remains the wallet's choice and not the
> policy's. Emitting a typed transaction carries the peer floor of R35.6A.18.
> Verified by construction, signing and decoder round-trip tests; network
> acceptance of an emitted typed swap transaction is not yet verified.

R35.6A.18 **Version boundary (recorded).** Typed-transaction decoding entered
the reference lineage within its public release history rather than being present
throughout it: a build at or before the public release designation `v2.0.0-beta`
reads the untyped legacy form only, and decoding of types `0x01` and `0x02` is
present from `v2.1.0-beta` onwards and unchanged at `v2.6.0-beta` and
`v3.0.0-beta`. Two consequences bind:

1. Accepting types `0x01` and `0x02` on the reading side restores parity with
   every reference build from `v2.1.0-beta` onwards. It does not add a
   capability the lineage lacks, and it needs no divergence entry.
2. A peer on a build at or before `v2.0.0-beta` cannot read a typed transaction
   we emit. This is a reason to keep `Legacy` as the built-in default policy
   (R35.6.3), and to be aware that the shipped coin configuration overrides it
   on several chains (see the note after R35.6.3), rather than a reason to restrict what we read; the reading and
   emitting sides have different compatibility floors and MUST NOT be collapsed
   into one decision. See D35.3.

R35.6A.19 **Acceptance is independent of emission.** The set of forms a build
will *read* MUST NOT depend on the form it *emits*: not on the coin's swap
gas-fee policy (R35.6.3), not on any configuration that restricts the form the
coin may send, and not on which activation route activated the coin. This is the
reference behaviour at both reference versions named in the derivation record --
the coin layer's byte-decode entry is a function of the bytes alone and consults
no coin state, so a reference build that *sends* only untyped legacy
transactions nevertheless reads, validates, re-serializes and recovers the
sender of an EIP-2930 or EIP-1559 transaction a counterparty sent, on every path
of R35.6A.1, the swap steps that read a maker's or a taker's payment included.
Emission there is separately restricted (see the note below); reading is not.
With R35.6A.18 this fixes the acceptance set of a reference build at the three
forms of R35.6A.2 for every build from the public release designation
`v2.1.0-beta` onwards, whatever its policy and whatever its configuration.

> **Upstream divergence (informative) -- per-coin cap on the emitted
> transaction type.** The reference lineage gates emission twice, not once. Next
> to the policy it reads an integer coin-configuration key `max_eth_tx_type`,
> the highest EIP-2718 transaction type the coin may send, on every activation
> route and with a token falling back to its platform coin's entry. When the key
> is absent the effective maximum is `0` -- untyped legacy only. A transaction
> whose type exceeds the coin's maximum is **refused at signing**: the send
> fails and does not fall back to a lower type, so a coin configured with a
> non-legacy policy but without a sufficient maximum cannot send a swap
> transaction at all. The public coins configuration the project ships sets
> `"max_eth_tx_type": 2` on each of the six coins that also carry a non-legacy
> `swap_gas_fee_policy`, and sets it explicitly to `0` on BNB (chain 56), which
> is how the reference keeps that chain on the untyped form. The cap applies
> only to transactions the project itself builds; it never reaches decoding
> (R35.6A.19).
>
> Reloaded honours the key (decision D35.7) exactly as the reference does by
> default: the integer key is read from the coin's own entry and, for a token
> that has none, from its platform coin's entry; an absent key means `0`; a
> transaction whose type exceeds the maximum is refused at signing and is neither
> rebuilt in a lower type nor broadcast. A value of the key that is not a
> non-negative integer is treated as absent. Reloaded offers **one opt-in
> divergence**: the node-level boolean `max_eth_tx_type_absent_unrestricted`
> (default `false`). When it is the boolean `true`, an absent key means
> unrestricted instead of `0`, so a coin whose configuration is silent about the
> cap keeps emitting typed transactions. The reason for offering it is that
> reading the absent key as `0` silently disables typed transactions on every
> coin whose configuration is silent about the cap; the shipped configuration
> sets the key on exactly the coins it means to speak about. Only the boolean
> `true` turns the switch on, so a typo or another value leaves the default. The
> switch never overrides a key that is present. It is listed in
> `GLEEC_COMPATIBILITY.md`.
>
> **Compatibility:** the default matches the reference lineage (and GLEEC KDF);
> no setting is needed for that behaviour. GLEEC KDF has no equivalent of the
> switch; its absent-key behavior is fixed.
>
> A further shipped key, `use_access_list`, appears on many EVM entries,
> including three of the six policy coins (AVAX, MATIC, MOVR, but not ETH,
> ETH-ARB20 or ETH-BASE). The reference's EVM coin layer does not
> read it and neither reference version emits an EIP-2930 transaction, so
> R35.6A.17's "the project emits no EIP-2930 transaction" is parity and the key
> is inert on both sides.

> **Upstream divergence (informative) -- strictness on input no chain can
> produce.** R35.6A.10 and R35.6A.11 each reject a payload the reference lineage
> accepts: a transaction followed by trailing bytes (which the reference folds
> into the identifier it reports), and a typed transaction with an all-zero
> signature (which the reference reports under the pre-EIP-155 placeholder
> sender). Neither payload can be a confirmed chain transaction, so no honest
> counterparty's bytes decode differently on the two sides, and no swap outcome
> changes for traffic that exists. Both ship as documented divergences with
> **no opt-in switch**, for the reasons recorded in D35.1; the operator-facing
> compatibility documents carry the entries, sourced from this section.

> **Upstream divergence (informative) -- identifier cross-check.** R35.6A.15
> requires a reconstructed typed transaction's recomputed identifier to agree
> with the node-reported one. The reference lineage carries the node-reported
> identifier through without recomputation, so a node reporting an identifier
> that does not match the bytes it also reported is detected here and not there.
> The check can only fire on an inconsistent or hostile node, and its effect is
> a refusal rather than a different value.

> **Upstream divergence (informative) -- chain id of a typed envelope.** The
> reference lineage's chain-id accessor derives the value from the legacy
> signature convention, and therefore reports *no chain id* for a typed
> transaction even though the envelope carries one; nothing on the
> foreign-transaction path consumes that accessor there. Exposing the envelope's
> chain id (R35.6A.9) is a superset with no wire effect, and R35.6A.9 forbids
> acting on it at decode time.

> **Code-quality finding (informative) -- identifier malleability from a
> trailing suffix.** In the reference lineage the identifier of a decoded
> transaction is taken over the whole input presented to the decoder, while the
> decoded fields are taken only from the extent the transaction's own length
> header declares. A caller that appends bytes therefore obtains a decoded
> transaction with unchanged fields and a changed identifier, and nothing
> refuses the input. The repair is the pair of rules this section already
> states: bound the digest to the declared extent of the one transaction, and
> refuse input longer than that.
> *(Trigger: apparent with little extra effort -- the identifier and the decoded
> fields of one and the same transaction are observably taken over different
> extents of the input.)*

> **Code-quality finding (informative) -- unsigned-transaction convention
> applied to typed forms.** In the reference lineage the condition that treats a
> transaction as unsigned, and so attributes it to the placeholder sender,
> depends on the two signature scalars alone. It therefore holds for every
> transaction form rather than only for the untyped one, although only the
> untyped form has an unsigned on-the-wire representation for the convention to
> describe. The repair is to restrict the convention to the untyped form, which
> is R35.6A.11.
> *(Trigger: apparent with little extra effort -- a pre-EIP-155 convention
> observably reaching transaction forms that postdate it and define no such
> state.)*

> **Code-quality finding (informative) -- zero substituted for a missing
> price in reported fees.** In the reference lineage the fee details of a
> transaction-history record take the node-reported price and substitute zero
> when the node does not report one, which is precisely the case a typed
> transaction can present. The record then states a fee of zero for a
> transaction that paid a fee. The repair is R35.6A.13: take the receipt's
> effective gas price, which is the amount actually paid and is reported for
> every transaction form.
> *(Trigger: apparent with little extra effort -- a zero stand-in for a value
> the source of the data does not always supply, in a field reported to an
> operator as an amount.)*

---

## 35.7 Implementation-substrate note (informative)

This note orients the implementer; it is not normative.

**Already present in reloaded:**
- the EVM coin type (the public `EthCoin` newtype and its `MmCoinEnum` variant),
  its coin-type enumeration (native ETH vs. ERC-20 vs. NFT), and the legacy
  builder that creates an EVM coin from coin config + request;
- the generic V2 activation entrypoints (platform-coin-with-tokens, single
  token) and the platform task substrate of ch. 48;
- one-shot `enable_eth_with_tokens`, `enable_erc20`, `enable_nft` (separate NFT
  handler), `get_token_info`, `get_swap_gas_fee_policy`,
  `set_swap_gas_fee_policy`, and `task::enable_eth::*`, routed on native and
  WASM, with the deviations recorded in the `Reloaded status` notes of §35.1,
  §35.2, §35.3 and §35.3A.

**Already present in reloaded, for §35.6A:** the vendored EVM transaction
module that the EVM coin decodes foreign transaction bytes through is the single
decoder every path of R35.6A.1 reaches, so the contract has one implementation
site rather than one per path. The untyped legacy form, and decoding of the two
accepted typed forms with the identifier, serialization-fidelity, signing-message
and refusal rules of §35.6A, are implemented there; the node-reply
reconstruction path of R35.6A.14 and the fee-source rule of R35.6A.13 are
implemented in the EVM coin itself. The provenance of that module is recorded in
[Chapter 34](34-provenance-ledger.md) §34.2 and is unaffected by the typed-form
work, which rests on the public specifications named in the footer and on a
dependency the project already carries.

**What must be added or changed:** the wire contract of §§35.1--35.3A where the
status notes record a deviation, the `task::enable_erc20::*` family, and the
wire-shape tests of §35.8A. The placement of these implementations should follow
the existing activation layout used by the other platform coins; their internal
decomposition is the implementer's choice.

---

## 35.8 Acceptance criteria

- `enable_eth_with_tokens` activates an EVM platform coin plus zero or more
  ERC-20 tokens in one call and returns `current_block`, the per-address platform
  and token information, and an always-present `nfts_infos`, in the
  single-address or HD shape (R35.1.3); `get_balances: false` omits balances and
  lists token `tickers` (single-address shape).
- With every supplied node unresponsive the call fails with `Transport`, a
  string `error_data`, HTTP 502 (R35.1.6).
- Malformed requests are rejected with the bound discriminant, `error_data`
  shape and HTTP status of R35.1.5 without partially activating the coin.
- `enable_erc20` adds a single ERC-20 token to an already-active single-address
  EVM platform and returns `balances`, `platform_coin`, lower-case
  `token_contract_address`, and `required_confirmations` (R35.2); `enable_nft`
  reaches the same handler and error contract (R35.2.4).
- `task::enable_eth::*` and `task::enable_erc20::*` deliver the same results as
  their one-shot counterparts (respectively the token-task result of R35.3A.5),
  with the error placement of R35.3.5 / R35.3A.3 / R35.3A.6, and the Trezor
  policy drives the bound in-progress / awaiting values through `status` /
  `user_action` (R35.3.2, R35.3.3).
- `get_token_info` returns the ERC-20 contract `symbol` and `decimals` (plus the
  configured ticker when known) for an active EVM platform, and rejects
  non-token / non-EVM protocols with the bound errors (R35.4).
- `get_swap_gas_fee_policy` / `set_swap_gas_fee_policy` round-trip a policy in the
  set `{Legacy, Low, Medium, High}` for an EVM coin, use exactly those method
  strings and the `swap_gas_fee_policy` field, and reject unsupported coins
  (R35.6). A round-trip alone does **not** satisfy R35.6.6: the stored policy
  must also change how a subsequent swap transaction is priced and which
  serialized form it takes (R35.6A.17). That part is implemented -- D35.4.
- The entire surface builds and is routed on native **and** WASM targets, with
  the MetaMask policy and `rpc_mode: "Metamask"` available only on WASM
  (R35.1.4, R35.1.4a).
- A counterparty's serialized transaction decodes on every path of R35.6A.1 when
  it is an untyped legacy, an EIP-2930 or an EIP-1559 transaction, and is
  refused when it is any other EIP-2718 type, with the identifier, the recovered
  sender and the re-serialized bytes all equal to what the chain reports
  (§35.6A).
- Node access follows §35.1.F: a node that answers HTTP 200 with a JSON-RPC
  error object is failed over like a dead node (R35.1.8), the answering node
  is tried first next time (R35.1.9), the request moves on from a node after
  10 s (R35.1.10) and Reloaded keeps that node's exchange for up to 30 s from
  its start (D35.11), the all-failed error is the last non-cutoff failure or a generic
  unreachable error (R35.1.11), signed transactions are broadcast to the
  highest-nonce nodes concurrently (R35.1.12), and no emitted text names a
  node by more than scheme, host and port (R35.1.14, R35.1.15).
- A swap completes against a peer whose swap gas-fee policy is a non-legacy tier
  (R35.6.3) -- the case that fails outright when only the untyped legacy form can
  be read.
- The three forms of R35.6A.2 decode on a coin whose policy is `Legacy` exactly
  as they do on a coin whose policy is a non-legacy tier, and on a coin
  activated through `enable` / `electrum` exactly as on one activated through v2
  or a task (R35.6A.19).

## 35.8A Wire-shape tests (binding)

Each test below serializes the response or error exactly as the dispatcher
would and asserts the `error_type` string, the JSON type of `error_data` (and its
field names and types for objects, or its absence), and the HTTP status. A test
that only checks an internal variant does not satisfy these rules.

- **T35.1** `enable_eth_with_tokens` with every node answering HTTP 502 (and,
  separately, refusing connections): `Transport`, string, 502 -- both with all
  token decimals in config and with a token whose decimals must be read
  on-chain.
- **T35.2** Chain-height read failing after a successful node probe (or with no
  probe): `Transport`, string, 502.
- **T35.3** Balance read failing (single-address): `Transport`, string, 502.
- **T35.4** Absent/zero `swap_contract_address` on a trading-capable coin, zero
  fallback, invalid node URL, unsupported URL scheme: `InvalidPayload`, string,
  400; absent `swap_contract_address` on a wallet-only coin succeeds.
- **T35.5** Empty and absent `nodes`: `AtLeastOneNodeRequired`, string, 400.
  Absent `erc20_tokens_requests`: `InvalidRequest`, string, 400.
- **T35.6** `Trezor` policy on the one-shot call: `UnexpectedDeviceActivationPolicy`,
  no `error_data` key, 400.
- **T35.7** Token whose protocol names another platform: `PlatformCoinMismatch`,
  no `error_data`, 400. Token with a non-checksummed configured contract
  address: `UnexpectedTokenProtocol`, object `{ticker, protocol}`, 400.
- **T35.8** `PrivKeyPolicyNotAllowed` serializes under that exact name with a
  string `error_data`, HTTP 500.
- **T35.9** `rpc_mode: "Metamask"` and `priv_key_policy: {"type":"Metamask"}` on
  a native build: `InvalidRequest`, string, 400; a string-form
  `priv_key_policy`: `InvalidRequest`.
- **T35.10** Success shapes: single-address with `get_balances` true and false
  (`balances` omitted, `tickers` only on the token entry, `nfts_infos` = `{}`);
  `pubkey` is 130 hex characters starting `04` without `0x`; HD shape with
  `ticker`, `wallet_balance.wallet_type = "HD"` and `nfts_infos`.
- **T35.11** `nft_req` accepted in both the wrapped and the bare form.
- **T35.12** `enable_erc20`: decimals read failing → `Transport`, string, **500**;
  balance read failing → `Transport`, string, 500; `token_contract_address`
  is lower-case; `PlatformCoinIsNotActivated` carries the platform ticker as a
  string; each `CustomTokenError` case serializes as tabled in R35.2.7.
- **T35.13** `enable_nft` failure classes of R35.2.8 serialize with the
  single-token discriminants.
- **T35.14** `task::enable_eth::init` on an active ticker: mmrpc-level
  `PlatformIsAlreadyActivated`, string, 400; a config-not-found ticker yields a
  `task_id` and later a status-level `PlatformConfigIsNotFound`.
- **T35.15** Trezor task: no hardware context → status-level `Internal`, string;
  a device button request is reported as `FollowHwDeviceInstructions`.
- **T35.16** `task::enable_erc20::init` errors of R35.3A.3 (in particular
  `TokenIsAlreadyActivated` with object `{ticker}` and
  `TokenProtocolParseError` at 400); terminal success shape of R35.3A.5 for a
  single-address platform; terminal `Transport` / `CouldNotFetchBalance` per
  R35.3A.6.
- **T35.24** *Failover on a JSON-RPC error body (R35.1.8).* Two stub nodes;
  the first answers HTTP 200 with a JSON-RPC error object (once with code
  `-32000` and a revert message, once with code `3`), the second answers the
  same `eth_call` with a result: the call returns the second node's result,
  the first node's error is logged at warn in the R35.1.15 form, and the
  second node is first in order for the next request (R35.1.9). Repeat with
  the first node answering HTTP 502, refusing the connection, and returning an
  undecodable body and a batch envelope: every variant advances to the second
  node.
- **T35.25** *All nodes revert (R35.1.11, item (b)).* Three stub nodes each
  answer `eth_call` with a JSON-RPC error object carrying distinct messages:
  the caller's error carries the **third** node's code and message, ends with
  ` (node <host>)` naming the third node's host-only form, and classes as an
  invalid-response (not `Transport`) failure. Variant: nodes one and two answer
  JSON-RPC errors and node three exceeds the cutoff: the caller's error is node
  **two**'s. Variant: every node exceeds the cutoff: a generic
  transport-class error that names no node.
- **T35.26** *Stickiness (R35.1.9).* Nodes A, B, C, D in that order; A and B
  fail, C answers: the next request goes to C first, then D, then A, then B.
  A second coin instance (re-activation) does not inherit the order.
- **T35.27** *Per-node cutoff (R35.1.10, item (d)).* A stub node that accepts
  the connection and then streams a body slower than the cutoff: the request
  moves to the next node after 10 s (± scheduler slack) even though the
  lower-layer timeout has not elapsed; with four such nodes the request fails
  after about 40 s and not earlier.
- **T35.28** *Host-only rendering (R35.1.14).* Activate with a node URL
  carrying userinfo, a path segment and a query string
  (`https://user:secret@rpc.example.org:8545/v3/APIKEY?token=X`) and make
  every node fail: the activation probe log, each per-node failure log, the
  all-failed error returned through the RPC envelope, and any embedded
  lower-layer text contain `https://rpc.example.org:8545` and contain none of
  `user`, `secret`, `/v3/APIKEY`, `APIKEY`, `token=X`. Repeat with a URL
  whose lower layer fails at DNS resolution, and, once a WebSocket transport
  exists, with a `wss://` URL; until then a `wss://` URL is rejected at
  activation and the variant asserts that the rejection names none of the
  URL's userinfo, path or query.
- **T35.29** *Error message names the node (R35.1.15).* The ` (node <host>)`
  suffix is present on a JSON-RPC-error outcome of R35.1.11 and absent on a
  transport-class outcome; `error_type`, `error_data` shape and HTTP status
  are unchanged by the suffix.
- **T35.30** *All-failed message lists hosts only (R35.1.11, R35.1.14).* With
  every node failing by non-2xx status, the single returned error names each
  node tried in host-only form and no node more than once.
- **T35.31** *Signed broadcast (R35.1.12, item (e)).* Three stub nodes report
  pending nonces 5, 7, 7: the signed transaction is sent to nodes two and
  three only, concurrently; node two answers a JSON-RPC error of the
  "already known" kind while node three accepts: the send succeeds. Variant:
  both reject: the send fails with the last rejection. Variant: no node
  answers the nonce request: six rounds one second apart, then failure.
- **T35.32** *Caller-supplied raw transaction (R35.1.12 last paragraph, item
  (e)).* `send_raw_transaction` with node one answering a JSON-RPC rejection
  and node two accepting: the RPC returns node two's hash; with both
  rejecting: node two's rejection text, suffixed per R35.1.15.
- **T35.33** *Batch envelope and token-metadata reads (R35.1.8 item (a),
  R35.1.13).* A node that answers a single `eth_call` with a batch envelope is
  failed over; `get_token_info` against a first node that answers the
  `decimals()` call with a JSON-RPC error and a second node that answers
  correctly returns the second node's values (binding for Reloaded, which
  takes the R35.1.13 choice per D35.8 (iv)).
- **T35.34** *Coin and list position in node log lines (R35.1.16).* A coin
  `ETC` with four configured nodes, of which the second as given fails the
  activation probe: the probe's line for it starts with `[ETC]` and carries
  the host-only form followed by `(node 2 of 4)`, whatever order activation
  drew. A per-node failure and a JSON-RPC error answer logged by the
  failover path, and a failing node of the nonce gathering, carry the same
  prefix and position. Two coins with nodes on one host and different paths
  produce lines that differ in the ticker; two nodes of one coin on one host
  produce lines that differ in the position. The returned texts of R35.1.11
  and R35.1.15 are unchanged.
- **T35.35** *URLs in the redacted wire dump (the rule after R35.1.17,
  D35.10).* Feed the dump's redaction an activation request for RIN and one for
  an EVM coin, whose server and node entries carry: a URL with userinfo, a path and a
  query; a URL with a path only; a URL whose path is `/`; an Electrum
  `host:port`; and, in another member, an error text that embeds a URL with a
  query. The redacted output keeps the ticker and every other member
  unchanged. Each URL keeps its scheme, host and port, shows `<redacted>` in
  place of each part it had, and contains none of the original userinfo,
  path or query. The `/` path and the `host:port` entry are unchanged. With
  the secrets switch on, the output equals the input.
- **T35.36** *Credentials in renderings (R35.1.17).* Build the EVM transport
  from a node URL carrying userinfo, a path segment and a query string (the
  URL of T35.28), and configure a `gas_station_url` and a gas-API provider URL
  that each carry a key in the path and in the query. The debug form of the
  transport, of each node entry and of the parsed activation request contains
  each URL's host-only form and contains none of the userinfo, path or query
  parts; the same holds for the display form of every error the activation
  and a failing request return. A node entry or request that carries no
  secret renders as before. Applies to the TRON client too (ch. 21 §21.9).
- **T35.37** *A cut-off exchange is kept; the first answer wins (the note
  after R35.1.10, D35.11).* With stub nodes and a scaled cutoff (the exchange
  bound is three times it):
  1. Node one answers 12 s into the request and node two answers HTTP 429 at
     once: the caller gets node one's answer, and node one is first in the
     order of the next request. With three nodes where the middle one is slow
     and the others fail at once, the stored order is the slow node, the node
     after it, the node before it.
  2. Node one answers at 15 s, node two (asked at the cutoff) would answer at
     18 s into the request: node one's answer is used.
  3. Node one answers at 12 s, node two hangs: the third node is never asked.
  4. Node one fails at 12 s while node two is being waited for: the wait for
     node two goes on and its answer is used.
  5. Every node fails at once: the error text and the timing are as before
     (no wait for any cutoff), for transport failures and for JSON-RPC errors.
  6. Every node hangs: the error is the unchanged "nodes unreachable" text and
     the request ends at (*N* − 1) cutoffs plus the exchange bound; each
     exchange was given the exchange bound.
  7. A kept exchange fails late (a transport failure, or a JSON-RPC error)
     while the last node fails or hangs: the error lists the late failure for
     that node, not a cutoff, and a late JSON-RPC error is the last non-cutoff
     failure.
  8. A transport with one node is unchanged: it gives up at the cutoff and its
     exchange bound equals the cutoff; an answer after it is not used.
  9. In every case above each node is asked at most once per request. The
     cutoff line and the late-answer line name the node in the host-only
     form of R35.1.14 and R35.1.16 and carry no path, query or credential.

## 35.8B Foreign-transaction decoding tests (binding)

The tests below are binding on §35.6A. Each one asserts against a value the
**chain** reports, never against a value this project computed: the vectors are
signed transactions fetched from a public chain by identifier, so the bytes, the
identifier and the sender correspond by construction and cannot all be wrong
together. A test that round-trips our own encoder against our own decoder proves
nothing about any of these rules and does not satisfy them.

- **T35.17** *Real-chain vectors.* For each of: an untyped legacy transaction, an
  EIP-2930 transaction with a non-empty access list, an EIP-1559 transaction with
  no access list, and an EIP-1559 transaction with a non-empty access list --
  assert that the decoded identifier equals the chain-reported identifier
  (R35.6A.5), that the recovered sender equals the chain-reported sender
  (R35.6A.7), and that re-serializing the decoded transaction yields the original
  bytes exactly (R35.6A.6). Use more than one chain, so that a chain-id-dependent
  mistake cannot pass.
- **T35.18** *The digest covers the envelope.* Assert that the digest taken over
  the typed payload with the type byte stripped differs from the chain-reported
  identifier. Without this, a decoder that happens to hash the right bytes is
  indistinguishable from one that is pinned to (R35.6A.5).
- **T35.19** *Refusal set.* Type bytes `0x00`, `0x03`, `0x04` and at least one
  unassigned value below `0x80` are each refused; a payload that is not a
  transaction at all is refused; each refusal surfaces in the single error class
  of R35.6A.16 and none of them is distinguishable from the others by any
  machine-readable field.
- **T35.20** *Refusals that protect attribution.* A vector with one byte of its
  signature altered does not recover the chain-reported sender; a typed envelope
  whose two signature scalars are zero is refused rather than attributed to the
  placeholder sender (R35.6A.11); a valid envelope with one byte appended is
  refused (R35.6A.10); a typed envelope with an out-of-range signature parity is
  refused (R35.6A.8).
- **T35.21** *Both production entry points.* The coin-layer byte-decode entry and
  the V2 swap-protocol transaction parser each accept an EIP-2930 and an
  EIP-1559 vector and yield the identifier and sender T35.17 asserts. Testing
  the decoder in isolation does not satisfy this: R35.6A.1 is a statement about
  call paths.
- **T35.22** *Node-reply reconstruction.* A node-reported EIP-2930 and
  EIP-1559 transaction object yields the same sender and identifier as decoding
  the same transaction's raw bytes (R35.6A.14); an object whose reported
  identifier disagrees with the recomputed envelope is refused (R35.6A.15); a
  node-reported type outside the accepted set is refused; the legacy branch's
  results are unchanged.
- **T35.23** *Fee reporting.* For an EIP-1559 transaction the history record's
  fee is computed from the receipt's effective gas price and is non-zero, and
  neither the maximum-fee nor the maximum-priority-fee value appears as the price
  (R35.6A.12, R35.6A.13). For a legacy transaction the reported fee is unchanged
  from the pre-typed behaviour.

## 35.8C Deferred Work

**D35.1** *Decision taken -- the two stricter refusals ship as documented
divergences with no opt-in switch.* R35.6A.10 (trailing bytes) and R35.6A.11
(all-zero typed signature) refuse input the applicable reference contract
accepts, which on its face engages this repository's rule that a deliberate
divergence ships with a scoped opt-back mechanism and its documentation in the
same change. The decision is that **no switch is offered**, on three grounds:

1. Neither input can be a confirmed chain transaction, so no honest
   counterparty's bytes decode differently on the two sides and no swap outcome
   changes for traffic that exists.
2. Accepting either lets a counterparty choose a value the project then reports
   as fact -- the transaction identifier in the first case, the sender in the
   second.
3. A switch here would be an opt-in to *weaken* validation, which this
   repository's contributor rules bar outright. An opt-back exists to let an
   operator recover a reference behaviour that is merely different; it is not a
   mechanism for restoring a reference behaviour that is worse.

This follows the precedent of the Electrum-dependency removal, which shipped as
a divergence stated plainly rather than as a switch that would not have been
safe to flip. The divergence is recorded in the operator-facing compatibility
documents; §35.6A is the source for those entries.

The decision remains the maintainer's to revisit: electing a switch would change
nothing in §35.6A except the addition of the opt-back and its entries in the
divergence documentation. Nothing else in this chapter depends on the outcome.

**D35.2** *Maintainer decision -- chain binding of a counterparty's
transaction.* R35.6A.9 keeps decoding chain-agnostic because the reference
lineage does. Whether a swap-validation site should additionally require a typed
envelope's chain id to equal the active coin's chain is open. It would be a
divergence in the direction of more validation, and it interacts with coins that
share an address space across chains; it is not settled by this chapter and MUST
NOT be added as a side effect of decoding work.

**D35.3** *Outgoing typed emission and the peer floor.* R35.6A.18 records that a
peer on a reference build at or before `v2.0.0-beta` cannot read a typed
transaction. The *built-in* default is the legacy policy (R35.6.3), but the
shipped coins configuration already sets a non-legacy tier per chain on six
coins (the note after R35.6.3), so on those chains the project emits a typed
swap transaction without the operator asking for one -- and the reference does
the same there. The peer floor is therefore already load-bearing on those six
chains, not hypothetical: a peer on a build at or before `v2.0.0-beta` cannot
read what we send them on ETH, MATIC, AVAX, ETH-ARB20, ETH-BASE or MOVR. The
open question is whether the emitted form should be gated on a negotiated peer
capability; it was not answered when the policy was made effective (D35.4), and
it is unaffected by the resolutions of D35.6 and D35.7.

**D35.4** *(Resolved.)* *The swap gas-fee policy had no effect on a transaction.*
R35.6.6 requires the stored policy to govern how the coin prices gas, and
R35.6A.17 requires it to decide which serialized form the coin emits; before
this resolution the policy was stored and echoed while every locally signed swap
transaction was an untyped legacy one priced from a single gas price. Resolved:
(a) the fee per non-legacy tier is the matching tier of the EIP-1559 estimate
that [Chapter 10](10-sse-streaming.md) exposes (configured gas API when present,
otherwise the internal fee-history estimator), so there is one tier definition;
(b) a type-`0x02` transaction is constructed and signed, and decodes back
through the §35.6A decoder with the same sender and identifier; (c) `Legacy`
remains the *built-in* default, but the shipped coins configuration overrides it
on six coins, so this resolution did make the peer floor of D35.3 load-bearing
on those chains -- see the corrected D35.3. Remaining: network acceptance of an emitted typed
swap transaction and the suitability of the tier values under real congestion
have not been exercised against a live chain.

**D35.5** *Chapter shape.* This chapter's canonical sections were, before this
pass, an *Acceptance criteria* section and a *Wire-shape tests* section with no
*Deferred Work* section at all, which chapter 01 R19 requires. This section
closes that gap for the deferrals above; the chapter still carries no
*Baseline Verifications* section, which R19 permits only when the chapter binds
no such claims. Confirming that is a separate pass over §§35.1--35.4.

**D35.6** *(Resolved -- maintainer decision, 2026-10-16.)* *The policy on the legacy
activation route.* R35.6.7 states the reference's single precedence, applied on
every activation route. Reloaded used to resolve the policy only on the v2 and
task routes, so a coin on one of the six chains the shipped configuration puts on
`Medium` emitted type-`0x02` swap transactions when activated through v2 or the
task family and untyped legacy ones when activated through `enable` /
`electrum`. Three directions had been open: (a) resolve the policy on the legacy
route too; (b) keep the split as a deliberate divergence; (c) accept the request
field on the legacy route but leave the configuration key unread there. The
maintainer chose (a), deliberately, paired with D35.7. The legacy route now
resolves request parameter, else configuration key, else built-in `Legacy`, with
the same resolver as the other routes, so the emitted form is a property of the
coin and not of the caller's choice of activation method. It also accepts the
`swap_gas_fee_policy` request field (ch. 55 R55.4.4) and parses it leniently: an
unrecognised value is ignored, not rejected, whereas the v2 and task routes
reject it (R35.1.1). The leniency is the specified behavior on that route and the
two parses are not unified. The divergence was emission-only (R35.6A.19) and
could not make a counterparty's transaction unreadable.

**D35.7** *(Resolved -- maintainer decision, 2026-10-16; default inverted the same day.)* *The per-coin cap on the
emitted transaction type.* The reference's second emission gate, the
`max_eth_tx_type` coin-configuration key described in the divergence note after
R35.6A.19, is honoured. Three positions had been open: adopt the reference
exactly (an absent key means `0`), do not adopt it at all, or honour the key
where present and treat its absence as unrestricted. The maintainer first chose
the third, then ruled that a compatibility switch exists to opt into a
divergence, so its default must be the reference behaviour at least before 1.0.
The default is therefore the reference reading: an absent key means `0`. A chain
the shipped configuration pins at `0` (BNB today) stays on the untyped form even
if an operator sets a non-legacy tier. A send whose type exceeds the cap is
refused at signing, in the signer, so every typed construction path is covered;
the send fails and no lower type is substituted. The divergence is opt-in: the
node-level boolean `max_eth_tx_type_absent_unrestricted`, default `false`, which
when `true` makes an absent key mean unrestricted. Activation logs the effective
cap and its source next to the policy. R35.6A.19 holds throughout: nothing here
narrows what the project reads.

> **Coverage gap on the withdraw path (cross-reference).** "Refused at
> signing, in the signer, so every typed construction path is covered" holds
> only for paths that reach the typed signer. The EVM **withdraw** paths do
> not: they always build the untyped envelope today, so the cap is never
> tested there — vacuously satisfied rather than enforced.
> [Chapter 57](57-evm-fee-inputs.md) R57.7.4 binds the cap check onto the
> withdraw path explicitly, **before** the transaction is built, as part of
> closing that chapter's R57.7.6; and [Chapter 19](19-nft-module-layout.md)
> §19.7 records the same for the two non-fungible withdrawals. Nothing in
> D35.7's resolution changes; the check simply has to be made at a second
> place once that path can emit a typed transaction.

**D35.8** *(Resolved -- maintainer decision, 2026-10-26.)* *Reloaded choices
left open by §35.1.F.* Four points the reference rows do not decide, or decide
in a way Reloaded need not copy, were open, and are resolved as follows. None
is peer-visible, so none carries a switch.

- (i) **A token shares its platform's live node order** (R35.1.7), instead of
  starting from a copy.
- (ii) **A batch fails the node as a whole**: should batching ever be
  introduced, a batch response in which any element carries a JSON-RPC error
  object, or which does not decode, is one node failure for the whole batch
  (R35.1.8, item (a)).
- (iii) **Requests on one coin instance run concurrently**, with the
  last-store-wins order of the *Informative* note after R35.1.10. The maintainer approved
  this on a written scenario analysis covering racing requests, flapping
  nodes, lock discipline, connection growth, slow or malicious nodes and the
  signed broadcast. The analysis found no blocked state and no new attack
  surface specific to concurrency.
- (iv) **The token-metadata reads go through the per-request failover**
  (R35.1.13).

The signed-transaction broadcast of R35.1.12 is implemented as bound there --
concurrently to every node that reported the highest nonce -- confirmed by the
same decision. Two Reloaded notes record what the implementation does where
the reference rows bind nothing or Reloaded departs: the coin-layer class
after R35.1.11, and the per-node bound of the nonce reads in R35.1.12 step 1.
The `docs/GLEEC_COMPATIBILITY.md` row for R35.1.14 / R35.1.15 is added with
the implementing change.

**D35.9** *(Open -- to be evaluated; maintainer decision, 2026-10-26.)* *A bound
on the nonce-increase wait.* Step 3 of R35.1.12 has no upper bound, in Reloaded
as in both reference rows (see the code-quality finding there). To be
evaluated: an upper bound on the wait, the distinct failure it surfaces, how
each swap step that can reach it handles that failure without losing track of
a transaction that is mined after all, and the scope of the lock held while
waiting. Any bound is a Reloaded divergence, not peer-visible. Nothing is
implemented; the evaluation belongs to the swap and transaction-path hardening
plan (`docs/plans/swap-transaction-path-hardening.md`).

*Resolved 2026-12-14 (maintainer decisions of 2026-12-12):* the status note of
2026-12-14 after T35.41, item 4: a bound of 30 seconds that fails no swap step
by itself, and the lock per chain and address as the scope of the lock.

**D35.10** *(Resolved 2026-10-28, maintainer decision.)* *Node URLs in the
redacted RPC wire dump.* R35.1.17 leaves the RPC wire dump to its own switch.
In its default, redacted mode the dump redacted members whose key names a
secret, and a node `url` member is not one of them, so an activation request
in the dump showed each node URL in full. The maintainer decided that the
redacted mode strips URLs to the host, with the condition that nothing which
is useful and not secret is stripped. The rule after R35.1.17 therefore
rewrites URLs only: it keeps scheme, host and port, marks each removed part
instead of dropping it silently, and leaves every other member as it was. A
URL's path is removed even though it is often harmless, because hosted
providers put the API key there and the dump cannot tell the two apart. The
change is to the dump's own redaction, not to R35.1.14 or R35.1.17. T35.35
tests it.

**D35.11** *(Resolved 2026-11-08, maintainer decision.)* *A node that hits the
cutoff is kept listening.* A request over two nodes failed as "all failed"
although the first node answered a little after the 10-second cutoff: the
second node, asked at the cutoff, had answered HTTP 429 at once, and the
first node's answer then arrived and was thrown away. R35.1.8 and R35.1.10
(both marked G) bind one node at a time and no deadline beyond about *N* ×
10 s, so keeping the exchange is a Reloaded divergence. The maintainer chose
option (A):

- **(A) Keep listening (chosen).** The request moves on at the cutoff, keeps
  the cut-off exchange for up to 30 s from its start, and accepts the first
  decodable success from any node already asked; after the last node it waits
  for the exchanges that are left. Nothing is sent twice. Worst case about
  (*N* − 1) × 10 s + 30 s. The rule is the note after R35.1.10.
- **(B) Wait only at the end (not taken).** An earlier node's answer is used
  only after the last node has failed. It has the same worst case and the same
  divergence, but is slower whenever the earlier node answers during a later
  attempt, and is no simpler to build.
- **(C) No change (not taken).** R35.1.8 and R35.1.10 stay as the reference
  has them; the field case stays a failed request, and the advice would be to
  put the less rate-limited node first.

The divergence is not peer-visible, so it has no switch, for the reason given
in D35.8. Two consequences are accepted. A request that ends while it still
holds kept exchanges (an earlier node answered, or the caller dropped the
request) drops them; the native HTTP task of such an exchange ends at its own
bound, 1 s past the 30 s, so a node that never answers holds a connection for
up to 31 s per request instead of 11 s. On the WASM target the browser fetch
cannot be aborted here, and the timer alone ends the wait at the bound (not
tested in a browser build: the WASM target is compile-checked only, and T35.37
runs on the native target). T35.37 tests the rule.

**D35.12** *(Resolved: the maintainer's decision of 2026-11-09 — item (i),
option (c), accept and log a warning; items (ii) and (iii) as written (`Legacy`
kept, no initial-policy key); to be reassessed after field use. Gated text of
§35.6.1, passed the KDF Dirty Gate on 2026-11-08.)* *Tendermint fee policy: three choices.* (i) A
Tendermint platform coin **without** `priority_gas_prices`: (a) accept `set`
of any value and price at the default, as the reference draft does; (b) refuse
`set` of a non-`Legacy` value with `NotSupported` (R35.6.9 item 2, the interim
rule; recommended, in line with the maintainer's preference on the EVM fee
path to fail rather than substitute silently); (c) accept and log a warning.
(ii) Whether `Legacy` is the right name for "the coin's default gas price" on
a Tendermint coin, or the enum gains a fifth value for that meaning — the
four-value enum is kept here because R35.6.3's values are a published surface
and a Tendermint coin needs no fifth meaning. (iii) Whether a Tendermint
coin's initial policy may be set by a coin- configuration key or an activation
parameter as an EVM coin's is (R35.6.7); the draft has neither, and R35.6.8
binds `Legacy` as the initial value. Chapter 36 D36.4 (field and level names)
is decided together with this item.

> **Pointer (2026-11-22, KDF Spec Reader, round 0.5.0-23; gate status as
> chapter 51 §51.6E states).** The legacy swap operations of an EVM coin are
> not part of this chapter. Their reference behavior is recorded in
> [chapter 51](51-legacy-v1-swap-state-machine.md) §51.6E: R86 (the secret
> is read from the claim transaction's call input only and is not compared
> with the secret hash), R87 (a spend or a refund is found through the swap
> contract's `ReceiverSpent` and `SenderRefunded` logs, in windows of the
> coin's `logs_block_range`, without reading the receipt) and R88 (refund
> eligibility by the local clock).

## 35.9 Provenance Footer

- *Inputs:* the published Komodo DeFi Framework API reference (the
  `enable_eth_with_tokens`, `enable_erc20`, `task_managed/enable_eth`,
  `enable_nft` pages, `common_structures/{activation,wallet,nfts,enums,error_types}`
  and the v20 index) -- governing where explicit; the EVM JSON-RPC, EIP-55,
  EIP-1559, ERC-20 ABI and CAIP-style chain identification specifications; for
  §35.6A additionally EIP-2718 (typed-transaction envelope framing and the
  reserved type range), EIP-2930 (access-list transaction payload), EIP-1559
  (priority-fee transaction payload), EIP-155 (legacy replay protection), and the
  keccak-256 and secp256k1 public-key-recovery specifications;
  reloaded's existing EVM coin type, activation entrypoints and task substrate
  (§35.7); signed transactions fetched from public EVM chains by identifier,
  with the identifier and sender those chains report, as the vectors §35.8B
  binds; the public coins configuration file the project ships (the
  `swap_gas_fee_policy`, `max_eth_tx_type` and `use_access_list` keys of its EVM
  entries, and the chain ids and tickers they sit on);
  [Chapter 10](10-sse-streaming.md) (the EIP-1559 fee-per-gas estimate
  named as the natural fee source in D35.4);
  [Chapter 17](17-swap-v2-evm-path.md) (V2 swap contracts);
  [Chapter 19](19-nft-module-layout.md) (NFT activation and pseudo-coin);
  [Chapter 21](21-tron-integration.md) (TRON platform specifics);
  [Chapter 22](22-walletconnect-v2.md) (WalletConnect sessions);
  [Chapter 38](38-utxo-coin-maintenance-and-features.md) (HD activation
  semantics); [Chapter 47](47-metamask-integration.md) (MetaMask policy);
  [Chapter 48](48-platform-coin-task-activation.md) (task substrate);
  [Chapter 50](50-evm-trezor-signing.md) (Trezor EVM path);
  [Chapter 55](55-coin-activation-wire-contract.md) (envelope, HTTP policy, task
  framework, backend-failure table).
- *Permitted-input classes used:* external public specification (the published
  KDF API reference; EVM/EIP/ERC/CAIP specifications); baseline source;
  behavioural observation of public networks (the chain-fetched transaction
  vectors of §35.8B, and the identifier and sender those chains report);
  cross-chapter contracts; Interop / wire-and-API-bound reuse (R29/R31) for the
  dictated method strings, JSON field names, serialized discriminants,
  `error_data` shapes, and the EIP-2718 envelope framing and payload layouts of
  §35.6A.
- *Sibling-allowlist consultations:* the chapters listed under *Inputs*.
- *Forbidden corpus:* consulted by the KDF Spec Reader (reference versions
  `v3.0.0-beta` and `v2.6.0-beta`) solely to decide behaviour where the public
  reference is silent, ambiguous or self-contradictory (marked **G**), including
  every HTTP status; and, for §35.6A, to establish which EIP-2718 transaction
  types the reference lineage accepts and refuses when reading a transaction it
  did not build, the error class a refusal takes, and the public release
  designations at which that acceptance set changed (named in R35.6A.18; those
  designations are the reference lineage's own public release tags and are the
  most precise locator this record gives). The transaction framing, payload
  layout, identifier, signing-message and signature-parity rules of §35.6A rest
  on the public specifications listed under *Inputs*. No private implementation
  expression is normative in this chapter. §35.6A and the sections cleared with
  it have **passed the KDF Dirty Gate** in two passes. A third Spec Reader pass
  on 2026-10-16 consulted the same two reference versions for three further
  behavioural facts: the single
  precedence by which the initial swap gas-fee policy is resolved on every
  activation route including the legacy one (R35.6.7 and the divergence note
  after it); the independence of the acceptance set from the policy, from any
  emission restriction and from the activation route (R35.6A.19); and the
  existence and semantics of a public coin-configuration key that caps the
  highest transaction type a coin may send, including its absent-key value and
  its refuse-rather-than-downgrade outcome, plus the observation that the
  neighbouring `use_access_list` key is not read at all (the divergence note
  after R35.6A.19). Those two rules, those two notes, the acceptance criterion
  that cites R35.6A.19, D35.6, D35.7 and the clause of the corrected D35.3
  stating that the reference emits a typed swap transaction on the same six
  chains **passed the KDF Dirty Gate** in a third pass on 2026-10-16 (PASS,
  0.02). The two earlier clearances do not cover that material, and the third
  does not replace them: §35.6A's *Clearance record* records the extent, method
  and measure of each of the three passes separately, as chapter 01 T1
  requires. The remainder of the D35.3 and D35.4 corrections made in the same
  pass rests on this repository's own code and on the public coins
  configuration. Every other section of this chapter rests on the inputs listed
  above.
- *Clean-context additions (forbidden corpus not consulted):* the informative note
  *Initial policy and shipped configuration* after R35.6.3, the "built-in default"
  wording of R35.6.3, and the reworded item 2 of R35.6A.18 were added on
  2026-10-15 and 2026-10-16 (commit `99a38e59b`) by a context that never read the
  forbidden corpus. They rest on this repository's own source (the activation
  precedence in `coins_activation` and `coins`, the signing path) and on the
  public coins configuration, which sets `swap_gas_fee_policy` for six EVM
  coins. The *Forbidden corpus* entry above does not apply to these lines, and
  they rely on none of the clearances recorded in §35.6A; the third pass read
  them only within its skim of the rest of the chapter.
- *Clean-context additions, second batch (forbidden corpus not consulted):* the
  resolutions of D35.6 and D35.7, the rewritten divergence note after R35.6.7,
  the second paragraph of the divergence note after R35.6A.19 (Reloaded's
  handling of the cap, its absent-key divergence and the compatibility switch),
  and the updates to the informative note after R35.6.3 were written on
  2026-10-16 by a context that never read the forbidden corpus. They state
  Reloaded's own decided behavior and rest on this repository's source and the
  public coins configuration. The reference facts they refer to (the single
  precedence, the absent-key value of `0`, refusal rather than downgrade) are
  those already cleared in the third pass and are not restated with new content.
  The Dirty Gate clearance recorded above covers neither the new paragraph nor
  the resolutions.
- *Fourth Spec Reader pass (2026-10-26), §35.1.F:* the forbidden corpus was
  consulted at the reference rows `v2.6.0-beta` and `v3.0.0-beta` (chapter 02
  §2.15A) solely to establish the observable multi-node access behavior bound
  in R35.1.7 -- R35.1.13 and recorded in the informative notes of §35.1.F:
  once-per-activation random order; per-request failover and which outcomes
  (including a success-status body carrying a JSON-RPC error object) advance
  to the next node; rotation of the answering node to the front; the 10 s
  per-node cutoff and the absence of an overall deadline; the single error a
  caller receives when every node fails; the concurrent highest-nonce
  broadcast of signed transactions and its unbounded nonce wait; the
  single-node token-metadata reads; and the unredacted full-URL error texts.
  The two rows agree on all of them. R35.1.14 and R35.1.15 and the
  `Reloaded divergence (2026-10-26)` note rest on this repository's own code
  and on the maintainer's instruction and consulted no corpus. The pass
  **passed the KDF Dirty Gate on 2026-10-26**; its extent, method and measure
  are recorded in the clearance statement at the head of §35.1.F. The
  clean-side edits made after that clearance (the dates, the clearance
  record, the HTTP-only scope sentence, the TRON naming-only wording, the
  nonce-agreement fact in the divergence note and the `wss://` condition in
  T35.28) were written by a context that never read the forbidden corpus and
  rest on this repository's own code.
- *Clean-side addition (2026-10-28), R35.1.16 and T35.34:* written by a
  context that never read the forbidden corpus, from an operator's report
  that a node failure line did not say which coin it belonged to and from
  the maintainer's instruction to keep host-only naming and add the coin
  ticker and the node's position in its list. They rest on this
  repository's own code and consulted no corpus, so chapter 01 R38 is not
  engaged. The §35.1.F wording now naming R35.1.14 -- R35.1.16 as the
  Reloaded-only rules is part of the same edit. The Dirty Gate clearance at
  the head of §35.1.F does not cover them.
- *Clean-context additions, node naming and credentials (2026-10-28, forbidden
  corpus not consulted):* R35.1.17 with its scope sentence and status note,
  the pointer after R35.1.14, the R35.1.17 mentions in the binding-scope note
  and the §35.1.F lead-in, the wire-dump rule after R35.1.17, T35.36, T35.35
  and D35.10 are Reloaded-original. They rest on the maintainer decision of
  2026-10-26 (host-only node naming everywhere, including fee-service URLs,
  except the RPC wire dump, which keeps its own secrets switch), his decision
  of 2026-10-28 on D35.10 and this repository's own code. They take no
  forbidden-class input, so chapter 01 R38 is not engaged and no gate pass is
  required.
- *Clean-context addition (2026-10-29, forbidden corpus not consulted):* the
  *Shared HTTP driver* paragraph of the R35.1.17 status note is
  Reloaded-original. It records the maintainer decision of 2026-10-29 to
  name the host of an abandoned request, from this repository's own code, so
  chapter 01 R38 is not engaged. The same holds for the *Errors of the shared
  HTTP layer* paragraph, which applies R35.1.17 to the errors of that layer.
- *Clean-context addition (2026-11-02, forbidden corpus not consulted):* the
  paragraph on resolving a node's hostname after R35.1.8 is Reloaded-original.
  It points to chapter 45 §45.6B, from the maintainer's decision of 2026-11-02
  and this repository's own code, so chapter 01 R38 is not engaged.
- *Clean-context addition (2026-11-08, forbidden corpus not consulted):* the
  note after R35.1.10, the pointer after R35.1.8, the clarified reference in
  D35.8 (iii), the closing sentence added to the log remark of R35.1.17's
  status note, the acceptance wording in §35.8, T35.37 and D35.11 are
  Reloaded-original. They rest on the maintainer decision of 2026-11-08 and
  this repository's own code; they take no forbidden-class input, so chapter
  01 R38 is not engaged and no gate pass is required.
- *Pointer added 2026-11-07 -- the note under the R35.1.1 table on the TRON
  platform protocol.* It restates chapter 21 §21.4's reference-behavior note
  in one clause and records this repository's as-built state from chapter 55
  D55.5; its reference clause passed the KDF Dirty Gate with its target in
  chapter 21. **KDF Dirty Gate: PASS on 2026-11-07, measure 0.00.**
  *Dirty Gate clearance (chapter 01 T1, R40).* PASS on 2026-11-07, measure
  0.00, no findings; the pointer was judged with its target, whose clearance
  is recorded in chapter 21's provenance footer of the same date.
- *Scoped addition (2026-11-08) -- §35.6.1 (the name-history note, R35.6.8,
  R35.6.9, the Reloaded status note, T35.38), the parenthetical added to
  R35.6.4, and D35.12.* **KDF Dirty Gate: PASS on 2026-11-08, measure 0.03, no
  findings** (chapter 01 R40; the attestation at the end of this item closes
  it). *Inputs:* the forbidden corpus at the rows `tendermint-priority-fee (as
  of 2025-07-24)` and `dev (as of 2025-07-18)` of chapter 02 §2.15A, consulted
  **only** to establish that the fee-policy RPC pair accepts a Tendermint
  platform coin and not a token at the draft row, how each policy value maps
  to a level or to the default price, the initial value, that a coin without
  the level array is accepted with no effect, and the method strings, request
  member and policy values the pair carried at that row and its base; the rows
  `v2.6.0-beta` and `v3.0.0-beta` were consulted **only** to confirm the
  method strings, request member and policy values this section already binds
  and that the pair accepts EVM platform coins only at both. Behavior and
  dictated method strings, request members and policy values only; no private
  identifier, function body, helper decomposition, error, log, comment or test
  text was reproduced. The Reloaded status note, the interim rule of R35.6.9
  item 2, T35.38 and D35.12 rest on this repository's own tree and documents
  and are Reloaded-original. *Dirty Gate clearance (chapter 01 T1, R40):*
  PASS, 2026-11-08. Extent: the Tendermint fee-computation and fee-descriptor
  surface — the Cosmos withdraw, staking and IBC fee descriptors, the swap
  fee-policy RPC pair and its policy enum, and the Tendermint protocol
  descriptor's gas-price members — compared at the row tendermint-priority-fee
  (as of 2025-07-24) against its base row dev (as of 2025-07-18) over the
  complete difference between those two states (nine source files, two of them
  test files), together with the public description, two review comments and
  three discussion comments of the draft pull request those rows record; and
  at the rows v2.6.0-beta and v3.0.0-beta for the released fee-policy method
  strings, request member and enum values, the explicit Cosmos fee descriptor,
  the handling of a foreign fee form on a Cosmos request, and the staking and
  IBC gas-limit defaults. Method: reading of the full inter-state difference
  and of the release-state passages, combined with mechanical text search of
  the candidate's added lines against identifier, numeric-constant,
  string-literal, name and number lists drawn from the compared states; no
  code-block tool run was needed (the candidate embeds only two one-line JSON
  wire examples). Measure: discretionary-similarity 0.03, read against the
  per-token forced-vs-free standard of chapter 01 R35/R39 (dictated wire,
  config, error-discriminant and contract-constant tokens excluded; FAIL on
  any private identifier, body or control-flow transcription, error/log
  wording, internal module tree or internal test name) — below threshold,
  PASS.
- *Clean-context addition (2026-11-09, forbidden corpus not consulted):* the
  recorded resolution of D35.12, the dated status notes after R35.6.9 and
  T35.38 (the decided behavior; the cleared interim text above them is
  unchanged), and the as-built note under §35.6.1 describe the maintainer's
  decision of 2026-11-09 and this repository's code. They take no
  forbidden-class input, so chapter 01 R38 is not engaged and no gate pass
  is required.
- *Pointer added 2026-11-18 (Spec Reader round 0.5.0-13) -- the note after
  R35.1.2.* It names chapter 43 R43.1F.2 -- R43.1F.6 and R43.1F.8 and states
  no behavior of its own; it travels with chapter 43 §43.1F for the KDF
  Dirty Gate. **KDF Dirty Gate: PASS on 2026-11-18, measure 0.02, no findings**, as recorded for §43.1F in chapter
  43's provenance footer.
- *Pointer added 2026-11-19 (Spec Reader round 0.5.0-15) -- the note after
  R35.1.3.* It names chapter 49 R49.32 -- R49.34 and restates their ticker
  set in one sentence; it states no behavior of its own and travels with
  chapter 49 §49.2.1 for the KDF Dirty Gate. **KDF Dirty Gate: PASS on
  2026-11-19, measure 0.02, no findings**, as recorded for §49.2.1 in chapter
  49's provenance footer.
- *Pointer added 2026-11-22 (Spec Reader round 0.5.0-21) -- the second note
  after R35.1.3.* It names chapter 49 R49.35 and R49.36 and states no
  behavior of its own; it travels with chapter 49 §49.2.2 for the KDF
  Dirty Gate. **KDF Dirty Gate: PASS on 2026-11-22, measure 0.03, no
  findings**, as recorded for §49.2.2 in chapter 49's provenance footer.
- *Clean-context addition (2026-11-20, forbidden corpus not consulted):* the
  status note of this date after the 2026-11-17 TRON platform note records
  that `TRON_ACTIVATION_AVAILABLE` is `true` and that a TRON coin is
  wallet-only while `TRON_SWAPS_AVAILABLE` is `false`. It rests on chapter
  21 D6 and R21.B3 and on this repository's code. No cleared sentence was
  edited.
- *Clean-context addition (2026-11-20, forbidden corpus not consulted):* the
  second status note of this date after the GasFree provider binding pointer
  (the two GasFree members with TRON switched on) corrects the switch value
  the note before it names. It rests on chapter 21 D6 and on this
  repository's code. No cleared sentence was edited.
- *Pointer added 2026-11-22, KDF Spec Reader, round 0.5.0-23 -- the pointer
  before §35.9.* It names chapter 51 §51.6E (R86, R87, R88) and summarizes
  what those rules record; its reference content is that of its target and
  is judged with it. **KDF Dirty Gate: PASS on 2026-11-22, measure 0.03, no
  findings**, as recorded in chapter 51 §51.16. No cleared sentence was
  edited.
- *Clean-side addition of 2026-12-05 (PR #580, forbidden corpus not
  consulted):* R35.1.12A and T35.39 -- T35.41, after the code-quality finding
  under R35.1.12. They record the maintainer's decision of 2026-12-05 and rest
  on public chain data of Polygon, on the raw transaction the reporter
  supplied and on this repository's code. They take no
  forbidden-class input, so chapter 01 R38 is not engaged and no gate pass is
  required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-11 (PR #594, forbidden corpus not
  consulted):* the status notes of 2026-12-11 after R35.1.12 and after
  R35.1.16 (the per-node line of a failed broadcast, the kind of a failed
  broadcast, the second broadcast of the same bytes). They record the
  maintainer's decisions of 2026-12-11 and 2026-12-12 and rest on public
  chain data of BNB Smart Chain, on the answers of public nodes of that
  chain and on this repository's code. The reference's behavior on these
  points was not checked and nothing is bound against it. They take no
  forbidden-class input, so chapter 01 R38 is not engaged and no gate pass
  is required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-12 (PR #616, forbidden corpus not
  consulted):* the status note of 2026-12-12 after R35.1.12 (the look after
  an accepted send). It records the maintainer's decision of 2026-12-12 and
  rests on this repository's code. The reference's behavior on this point
  was not checked and nothing is bound against it. It takes no
  forbidden-class input, so chapter 01 R38 is not engaged and no gate pass
  is required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-13 (PR #625; forbidden corpus not
  consulted):* the status note of 2026-12-13 after R35.1.12 (the read of a
  kept transaction, and the second broadcast for every transaction that
  has that read). It records the maintainer's decisions of 2026-12-12 and
  rests on this repository's code. The reference's behavior on these points
  was not
  checked and nothing is bound against it. It takes no forbidden-class
  input, so chapter 01 R38 is not engaged and no gate pass is required. No
  cleared sentence was edited.
- *Clean-side addition of 2026-12-14 (PR #629; forbidden corpus not
  consulted):* the status note of 2026-12-14 after R35.1.12 (the look for a
  kept transaction
  that a node holds) and the test row T35.42 inside it. It records the
  maintainer's decision of 2026-12-14 and rests on this repository's code.
  The reference's behavior on this point was not checked and nothing is
  bound against it. It takes no forbidden-class input, so chapter 01 R38 is
  not engaged and no gate pass is required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-14 (PR #630; forbidden corpus not
  consulted):* the status note of 2026-12-14 after R35.1.12 (the hand-over
  of the send
  to a recovery attempt). It points at chapter 51 §51.6J, records the
  maintainer's order of 2026-12-12 and rests on this repository's code. It
  takes no forbidden-class input, so chapter 01 R38 is not engaged and no
  gate pass is required. No cleared sentence was edited. Its addition of
  2026-12-14 names the look of the status note of the same day (PR #629)
  for the second broadcast of a recorded transaction and records the
  maintainer's decision of 2026-12-14.
- *Clean-side addition of 2026-12-14 (forbidden corpus not consulted):*
  the status note of 2026-12-14 after T35.41 (one rule for every nonce
  read) with the test rows T35.43 to T35.47, and the dated line under
  D35.9. It records the maintainer's decisions of 2026-12-12 to
  2026-12-15 and rests on
  this repository's code and on the cleared text of R35.1.12 and R35.1.12A
  and of chapter 51 R100.
  It takes no forbidden-class input, so chapter 01 R38 is not engaged and
  no gate pass is required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-15 (forbidden corpus not consulted):*
  the status note of 2026-12-15 after T35.41 (a send that waits for the
  lock while the node is stopping) with the test row T35.48. It records
  the maintainer's decisions of 2026-12-15 and rests on this
  repository's code and on the status note of 2026-12-14 before it. It
  takes no forbidden-class input, so chapter 01 R38 is not engaged and
  no gate pass is required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-16 (PR #637; forbidden corpus not
  consulted):* the status note of 2026-12-16 after R35.1.12 (the look at
  the nonce before a second broadcast) with the test row T35.49. It
  records the maintainer's decisions of 2026-12-15 and rests on this
  repository's code and on the status notes before it. It takes no
  forbidden-class input, so chapter 01 R38 is not engaged and no gate
  pass is required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-16 (forbidden corpus not consulted):* the
  status note of 2026-12-16 after T35.47 (the nodes of an EVM coin follow
  chapter 64) with the test rows T35.50 to T35.56. It records the maintainer's
  decisions of 2026-12-15 and 2026-12-16 and rests on chapter 64 and on this
  repository's code. It takes no forbidden-class input, so chapter 01 R38 is
  not engaged and no gate pass is required. No cleared sentence was edited.
- *Pointer added 2026-12-17 -- the note after the Reloaded status of R35.3A.7.*
  Reloaded-original; it names the status note of that date in chapter 55 and
  states no behavior of its own. No forbidden-class input; it needs no Dirty
  Gate pass. No cleared sentence was edited.
- *Clean-side addition of 2026-12-19 (PR #677) -- the status note after
  T35.56 (what each node can do for a swap) with the test rows T35.57 to
  T35.61.*
  Reloaded-original; it records the maintainer's decisions of 2026-12-19 and
  rests on chapters 17, 51 and 64 and on this repository's code. It takes no
  forbidden-class input, so chapter 01 R38 is not engaged and no gate pass is
  required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-21 (PR #687) -- the status note after
  T35.61 (a node that serves logs only through a filter) with the test row
  T35.62.*
  Reloaded-original; it rests on chapter 17 (status note of 2026-12-21 after
  R17.8.2) and on this repository's code. It takes no forbidden-class input,
  so chapter 01 R38 is not engaged and no gate pass is required. No cleared
  sentence was edited.
- *Clean-side addition of 2026-12-23 -- the rule R35.1.18 (request headers of
  an EVM node, and request headers by host) with the test rows T35.63 to
  T35.66.*
  Reloaded-original; it records the maintainer's decisions of 2026-12-23 and
  rests on R35.1.14, R35.1.17, chapter 21 R-N9 and this repository's code. It
  takes no forbidden-class input, so chapter 01 R38 is not engaged and no
  gate pass is required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-23 -- the status note after T35.62 (a node
  whose probe log reads fail at the HTTP level) with the test row T35.67.*
  Reloaded-original; it records the maintainer's decision of 2026-12-23 and
  rests on chapters 17 and 64 and on this repository's code. It takes no
  forbidden-class input, so chapter 01 R38 is not engaged and no gate pass is
  required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-26 -- the status note after T35.67
  (counting the requests sent to EVM nodes) with the test rows T35.68 and
  T35.69.*
  Reloaded-original; it records the maintainer's decision of 2026-12-26
  (decision D7 of the plan) and rests on the plan
  `evm-call-grouping-and-caching`, chapters 17, 51 and 64, and this
  repository's code. It takes no forbidden-class input, so
  chapter 01 R38 is not engaged and no gate pass is required. No cleared
  sentence was edited.
- *Clean-side addition of 2026-12-27 -- the status note after T35.69
  (cached balance and allowance reads for the order-time checks) with the
  test rows T35.70 to T35.75.*
  Reloaded-original; it records the maintainer's decisions of 2026-12-26
  and 2026-12-27 (decisions D1, D8 and D9 of the plan, and the answers on
  the allowance lifetime, `get_token_allowance` and the balance stream) and
  rests on the plan
  `evm-call-grouping-and-caching`, chapters 17, 51 and 57, and this
  repository's code. It takes no forbidden-class input, so chapter 01 R38 is
  not engaged and no gate pass is required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-31 (a maintainer decision) -- the status
  note after T35.75 (the order loop's re-check and the bot's pass send fewer
  requests) with the test rows T35.76 to T35.78.* Reloaded-original; it
  records the maintainer's decision and a maker's call counts, and rests on
  the plan `evm-call-grouping-and-caching`, chapters 38 and 57, and this
  repository's code. It takes no forbidden-class input, so chapter 01 R38 is
  not engaged and no gate pass is required. No cleared sentence was edited.
- *Clean-side addition of 2027-01-01 (a maintainer decision of 2027-01-01) --
  the status note after T35.78 (balance reads in one call, and one balance
  watch per platform, with the lifetime in blocks and the fresh read of the
  group) with the test rows T35.79 to T35.91, of which T35.85 and T35.86
  are not used.* Reloaded-original; it records the maintainer's decisions
  and rests on the plan `evm-call-grouping-and-caching`, chapters 38, 51,
  57, 60 and 64, the public interface of Multicall3
  (<https://github.com/mds1/multicall3>, MIT; function signatures only), and
  this repository's code. It takes no forbidden-class input, so chapter 01 R38 is
  not engaged and no gate pass is required. No cleared sentence was edited.
- *Pointer added 2026-12-20 -- the note after the status note "TRON switched
  on" of 2026-11-20.* Reloaded-original; it names the status notes of that
  date in chapter 21 and states no behavior of its own. No forbidden-class
  input; it needs no Dirty Gate pass. No cleared sentence was edited.
