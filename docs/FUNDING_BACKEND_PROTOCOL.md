# Funding backend protocol, version 1 (draft)

**Draft 1, 2027-01-02.** For agreement with the first host wallet. Nothing in this document is
implemented, and every value marked *(draft)* is a proposal. The design it belongs to is plan
[`external-funding-backend`](plans/external-funding-backend.md); read its "Management summary" first.

This draft defines three calls in full: **status**, **hold** and **build**, and the session of the
socket binding (section 2.4). The other calls of the plan (describe, balance, receive address,
release hold, look up, sent) are listed in section 12 and defined in the next draft.

## 1. Roles in one paragraph

The node (KDF Reloaded) runs the swap. The host (a wallet that has already synced the coin) holds the
keys and the funds. The node is the client: it asks the host to set an amount aside for a swap
(**hold**) and to build and sign the transactions that fund the swap (**build**). The host never
broadcasts; the node validates what the host built and broadcasts it. Claiming and refunding an HTLC
need no call of this protocol.

## 2. Conventions

### 2.1 Messages

- JSON-RPC 2.0. The node sends requests, the host answers. Requests can be open at the same time and
  are answered in any order, matched by `id`.
- On the socket binding a message is a four-byte unsigned big-endian length followed by UTF-8 JSON.
  The largest message is 1 MiB *(draft)*; a longer or malformed frame closes the session. The
  callback binding carries the same JSON without the length.
- Method names: `funding.status`, `funding.hold`, `funding.build`. `params` is always an object.
- A member the receiver does not know is ignored in a result and refused in a request (`invalid_params`),
  so that a request's identity (section 3) never covers something the host did not read.

### 2.2 Types

| Type | Form |
|---|---|
| amount | a decimal integer string in atomic units, no sign, no leading zero: `"150000000"`. Never a JSON number |
| bytes | a lowercase hexadecimal string, two characters per byte |
| transaction identifier, block hash | bytes in display order (as block explorers show them) |
| height | a JSON integer, 0 to 4294967295 |
| time | a JSON integer, seconds since the Unix epoch, UTC |
| identifier | a string of 1 to 64 characters from `A-Z a-z 0-9 - _ . :`, opaque to the other side |
| asset | a ticker string as the node's coins file names the coin |

A price is never sent as a number: it is the exact ratio of the two amounts of the swap context
(section 5).

### 2.3 Errors

A refusal is a JSON-RPC error. Protocol faults use the standard codes (`-32700` parse error, `-32600`
invalid request, `-32601` unknown method, `-32602` invalid params). Every other refusal uses code
`-32000` *(draft)* and is told apart by `data.type`:

```json
{"jsonrpc": "2.0", "id": 7,
 "error": {"code": -32000, "message": "more spendable inputs are needed",
           "data": {"type": "needs_more_inputs"}}}
```

`message` is for a log and is never parsed. The types, with what the node does on each:

| `data.type` | Meaning | Calls | The node then |
|---|---|---|---|
| `not_ready` | the host is not in the ready state; `data.state` is `catching_up`, `signing_locked` or `not_available` | hold, build | declines the match or fails the step; may repeat the same request later |
| `invalid_params` | a member is missing, unknown or malformed; `data.member` names it | all | treats it as a fault of its own; does not repeat |
| `wrong_wallet_or_chain` | `wallet_id` or `chain_id` of the context is not the host's | hold, build | treats the host as not available |
| `not_approved` | the order is unknown to the host, canceled, or the request exceeds what its user approved | hold, build | declines the match or fails the step; does not repeat |
| `insufficient_funds` | the available amount is below the hold; `data.available` is an amount | hold | declines the match |
| `needs_more_inputs` | the amount is available, but the steps cannot be funded from independent spendable inputs | hold | declines the match |
| `request_mismatch` | the `request_id` is known with other parameters | hold, build | treats it as a fault of its own; never sends a new identifier for the step |
| `hold_unknown` | the `hold_id` is unknown, or belongs to another swap | build | fails the step |
| `step_not_held` | the hold does not cover this purpose, the step was released, or the purpose is already built under another `request_id` | build | fails the step |
| `exceeds_hold` | the build asks for more than its step of the hold: another sum of outputs, or a fee rule that allows more than the step's `tx_fee_max` | build | treats it as a fault of its own; fails the step |
| `output_mismatch` | the outputs the host recomputed differ from the stated ones; `data.index` is the output | build | treats it as a fault of its own; fails the step |
| `validity_unacceptable` | the host cannot build for the stated heights or lock time; final for this `request_id` (section 3) | build | fails the step, or repeats with a new request only under section 11 |
| `fee_unacceptable` | the host cannot build within the fee rule | build | fails the step |
| `build_failed` | the build did not produce a transaction; nothing was signed and nothing stays reserved beyond the hold | build | fails the step |
| `internal` | any other fault of the host | all | as a timeout (section 11) |

In the state `not_available` the host gives no detail in any answer: a locked application, another
wallet in front and a hidden wallet look the same to the node.

### 2.4 The socket session

The socket binding (the node as a separate process) is authenticated and encrypted by a Noise
handshake with a pre-shared key. The callback binding runs inside one process and has no session.

- **Key.** 32 random bytes that the host creates for every start of the node and hands to it over a
  private inherited channel (standard input or an inherited descriptor) before the node connects.
  Never on a command line, in a log or in a saved file, and never used for a second start.
- **Handshake.** `Noise_NNpsk0_25519_ChaChaPoly_SHA256` *(draft: the pattern is agreed, the suite is
  a proposal)*, with the node as initiator and the prologue `funding-backend/1` in ASCII. Both
  handshake messages have an empty payload: **no request and no result travels inside the
  handshake.** The first request is sent when the handshake has completed.
- **After the handshake** every byte is carried in Noise transport messages, each preceded by its
  length as two bytes, big-endian, and at most 65535 bytes long with its authentication tag. The
  frames of section 2.1 form one byte stream that is cut into transport messages wherever needed, so
  a frame longer than one transport message continues in the next.
- **Failure.** A handshake that fails, or a transport message that does not authenticate, closes the
  connection with no answer. The node may connect again with the same key while it runs; every
  connection has fresh ephemeral keys, so a recorded message fits no other session.
- **What it proves.** That the peer holds the key of this start: for the host, that the peer is the
  node it started; for the node, that the peer is the program that started it. It grants no spending
  authority; every hold and build is still checked against the user's approval.

## 3. Identity and idempotency

- **`request_id`.** The node chooses one for each request that can lead to an irreversible step: one
  for the hold of a swap, and one for each funding step of a swap. It is the same on every repeat.
- **Parameter hash.** The identity of a request is its method, its `request_id` and the SHA-256 of its
  `params` object in the canonical form of RFC 8785 (JSON Canonicalization Scheme). Every value of
  this protocol is a string, an integer, a boolean, an array or an object, so the canonical form has
  no number-format cases.
- **Both sides persist** `request_id` and the hash before they act: the node before it sends, the host
  before it records a hold or signs. The records survive a crash, a restart and a new session.
- **A repeat with the same hash** returns the original result and changes nothing: no second hold,
  no second transaction, no further inputs reserved. The record answers in the states `ready`,
  `catching_up` and `signing_locked`, since nothing new is signed for it. **In `not_available` it
  does not answer:** every hold and build, a repeat included, is refused with `not_ready`, so that a
  host which withholds a wallet hands out nothing of it.
- **A repeat that arrives while the first copy is still being worked on joins it.** Both get the one
  result; no second hold or build starts, and the repeat is not refused.
- **A repeat with another hash** is refused with `request_mismatch`.
- **A refusal leaves no record:** a refused request that is sent again is judged anew. There are two
  exceptions: `request_mismatch`, and `validity_unacceptable`, which is final for its `request_id`:
  the host records it, and every later copy of that request gets the same refusal.
  The node may then ask for the step under a new `request_id` (section 11), and a late copy of the
  old request can no longer be built next to its successor.
- **A timeout authorizes nothing.** The node never answers a missing reply with a new `request_id`
  for the same step. It repeats the same request, or asks with look up (section 12).

## 4. States

**Host state** (reported by status):

| State | Meaning | status | hold, build |
|---|---|---|---|
| `ready` | synced and able to sign | full snapshot | answered |
| `catching_up` | syncing, rescanning or recovering | full snapshot; the balance may be behind | a new request: `not_ready`; a repeat: answered from the record |
| `signing_locked` | the wallet can be read, not spent from | full snapshot | a new request: `not_ready`; a repeat: answered from the record |
| `not_available` | the host does not serve now | `state` only | `not_ready`, a repeat included |

**Hold state:** `held` (an amount is set aside for steps that are not built yet) → `consumed` (every
step of the hold is built) or `released` (the steps that were not built have ended, by the node or at
`valid_until`). A release never touches a built step: its inputs stay reserved as a built request.

**Request state of a build:** `unknown` → `built` (signed bytes exist and their inputs are reserved) →
`sent` (the node reported that the network accepted it) → `resolved` (final, or expired unmined, by
the profile's rule). Inputs of a built request stay reserved until it is resolved, whatever else
happens. **The host alone decides that a request is resolved** and when the inputs of an expired
transaction are spendable again; the node never says so, and no call exists for it. The node sees
the result in `balance` of status.

## 5. The swap context

Every hold and build carries a `context` object, so that the host can check the request against the
order its user approved. Members marked "build" may be absent in a hold, because the node does not
know them that early.

| Member | Type | Required in | Meaning |
|---|---|---|---|
| `wallet_id` | identifier | hold, build | the wallet the node is bound to, from describe |
| `chain_id` | identifier | hold, build | the chain, from describe |
| `order_id` | identifier | hold, build | the order, as the node returned it when the host placed it |
| `swap_id` | identifier | hold, build | the swap |
| `protocol` | string | hold, build | the swap protocol; `"legacy"` in version 1 |
| `role` | `"maker"` or `"taker"` | hold, build | the node's role |
| `pay` | `{asset, amount}` | hold, build | what this wallet pays in the swap: the swap payment, without fees |
| `receive` | `{asset, amount}` | hold, build | what the swap returns. `receive.amount` : `pay.amount` is the exact price |
| `protocol_fee` | `{amount, address}` | hold, build (taker) | the protocol fee and its destination; absent for a maker |
| `own_pubkey` | bytes (33) | build | the node's HTLC public key of this swap |
| `counterparty_pubkey` | bytes (33) | build | the counterparty's HTLC public key |
| `secret_hash` | bytes (20 or 32) | build | the hash the payment is locked to |
| `payment_lock_time` | time | build | the lock time of this wallet's payment: the refund is possible from then |
| `counterparty_lock_time` | time | build | the lock time of the counterparty's payment |

The node keeps no approval state and never asks the user. The host keeps, per `order_id`, what its
user approved, the completed fills and the active holds, and checks every request against the
remainder.

## 6. `funding.status`

`params`: `{}`. No `request_id`: the call changes nothing.

Result, one consistent snapshot:

| Member | Type | Meaning |
|---|---|---|
| `state` | string | the host state of section 4 |
| `snapshot` | integer | a counter that rises with every change of the snapshot, so that the node can order two answers |
| `wallet_id`, `chain_id` | identifier | as in describe |
| `can_hold`, `can_build` | boolean | whether a hold or a build would be accepted now |
| `scanned_height`, `scanned_block_hash` | height, block hash | the block the wallet has scanned through |
| `tip_height` | height or null | the chain tip the host knows; it is not the scanned height |
| `sync` | string | `synced`, `syncing`, `rescanning` or `recovering` |
| `balance.spendable` | amount | funds the wallet can spend now as inputs of a funding transaction (the profile defines this) |
| `balance.reserved` | amount | the part of `spendable` that a new hold cannot take: the amounts of held steps that are not built, and the full value of the unspent inputs that built requests reserve (their change is not spendable before it is mined). A host that sets whole inputs aside for a hold counts those inputs in full |
| `balance.available` | amount | `spendable` minus `reserved`: what a new hold can take |
| `balance.pending` | amount | funds the wallet expects to become spendable without any action: its own change and receipts that are not spendable yet (what exactly it counts is an open point) |
| `transport_ready` | boolean | whether the host's proxy, if it provides one, accepts connections |

- In `not_available` the result has `state` only.
- The node polls, every 5 seconds *(draft)* while the coin has an open order or a running swap, and
  before it answers a balance question when its last snapshot is older than that.
- The node serves balance questions only in the `ready` state. In every other state its own RPC
  answers "funding backend not ready" with a reason, never a zero and never an older figure:

  | Host state, or fault | The node's reason |
  |---|---|
  | `catching_up` | `syncing` |
  | `signing_locked` | `locked` |
  | `not_available`, no answer, another `wallet_id`, or another `chain_id` | `unavailable` |
  | `ready`, but `scanned_block_hash` is not in the node's chain view at `scanned_height`, or `scanned_height` lags too far | `syncing` |

- **Orders follow `balance`.** While the host is ready and `available` is below what an own order
  needs, the node pauses the order if `available` and `pending` together cover it, and shrinks or
  cancels it otherwise. A paused order resumes when a later snapshot shows the funds in `available`.
  No other call tells the node that funds are back.
- The last two rows are the node's own judgement of a host that calls itself ready: it then asks for
  no hold and no build. How far `scanned_height` may lag the node's tip is an open point (section
  13).

```json
{"jsonrpc": "2.0", "id": 1, "result": {
  "state": "ready", "snapshot": 4412, "wallet_id": "w-5f0c", "chain_id": "arrr-main",
  "can_hold": true, "can_build": true,
  "scanned_height": 4161185, "scanned_block_hash": "0000…c7a1", "tip_height": 4161185,
  "sync": "synced",
  "balance": {"spendable": "150000000", "reserved": "20010000", "available": "129990000",
              "pending": "0"},
  "transport_ready": true}}
```

(Long values in the examples are shortened with "…".)

## 7. `funding.hold`

Sets an amount aside for one swap, before either party has paid anything. A maker's node asks when a
match arrives, before it answers the match; a taker's node asks at the start of its swap, before it
pays the fee.

`params`:

| Member | Type | Meaning |
|---|---|---|
| `request_id` | identifier | one per swap |
| `context` | object | section 5, the "hold" members at least |
| `steps` | array | the funding transactions the swap will need, in the order they will be built |
| `steps[].purpose` | `"fee"` or `"payment"` | a taker has both, a maker only `"payment"` |
| `steps[].amount` | amount | the sum of the step's outputs |
| `steps[].tx_fee_max` | amount | the highest transaction fee the step may pay |
| `valid_until` | time | from when the host may end, by itself, the steps of the hold that are not built. The node sets it no earlier than the latest time at which the swap can still ask for its last step |

The held amount is the sum of `amount` and `tx_fee_max` over the steps.

The host grants the hold only when all of these are true:

1. it is in the `ready` state;
2. the context matches an order its user approved, within what is left of it;
3. the held amount is within `balance.available`;
4. it can fund **each step from spendable inputs that no other step, no other hold and none of its
   own sends uses**, so that no step waits for the change of another. If the amount is there but such
   inputs are not, it refuses with `needs_more_inputs`.

It records the hold durably before it answers. It may reserve specific inputs inside; the protocol
speaks only of the amount. A grant needs no proof, no broadcast and no network round trip; the host
answers within 10 seconds *(draft)* or refuses.

Result:

| Member | Type | Meaning |
|---|---|---|
| `hold_id` | identifier | names the hold in later calls |
| `held` | amount | the amount set aside |
| `valid_until` | time | as requested, or earlier if the host's authorization ends earlier |

A grant means that the host has checked the funding plan against its current spendable state and its
user's approval, has set the amount aside against its own sends and other swaps, and will build the
steps when asked. It is no guarantee against a chain reorganization or a failure of the device.

If no answer arrives in time, the node declines the match and releases by `request_id` (release hold,
section 12), since the hold may have been granted.

A hold ends step by step. A swap that ends after its fee step is built and before its payment step
(an ordinary failed swap) is released by the node, and the release ends the payment step; the fee
step stays a built request. A repeated hold request is answered from the record as section 3 says.

```json
{"jsonrpc": "2.0", "id": 2, "method": "funding.hold", "params": {
  "request_id": "5d2f…9e41:hold",
  "context": {"wallet_id": "w-5f0c", "chain_id": "arrr-main", "order_id": "b7c1…02aa",
              "swap_id": "5d2f…9e41", "protocol": "legacy", "role": "taker",
              "pay": {"asset": "ARRR", "amount": "1000000000"},
              "receive": {"asset": "KMD", "amount": "2500000000"},
              "protocol_fee": {"amount": "1287001", "address": "zs1…fee"}},
  "steps": [{"purpose": "fee", "amount": "1287001", "tx_fee_max": "10000"},
            {"purpose": "payment", "amount": "1000000000", "tx_fee_max": "10000"}],
  "valid_until": 1798900000}}
```

## 8. `funding.build`

Builds, proves and signs one funding transaction of a held swap, and returns it without broadcasting.

`params`:

| Member | Type | Meaning |
|---|---|---|
| `request_id` | identifier | one per swap and step |
| `hold_id` | identifier | the hold of the swap |
| `purpose` | `"fee"` or `"payment"` | a step of the hold |
| `context` | object | section 5, every member required for a build |
| `template` | string | how the outputs follow from the context (section 9) |
| `outputs` | array | the outputs in order, as the node computed them (section 9.1) |
| `validity.target_height` | height | the height the transaction is built for; it fixes the transaction version and consensus branch |
| `validity.expiry_height` | height | the last height at which the transaction can be mined |
| `fee_rule` | object | `{"kind": "fixed", "amount": A}`, `{"kind": "rate", "per_kb": A, "max": A}` or `{"kind": "host_decides", "max": A}` |

A build stays within its step of the hold: the amounts of `outputs` sum to the step's `amount`, and
the most the fee rule allows (`amount` of a fixed rule, `max` of the others) is not above the step's
`tx_fee_max`. Anything else is `exceeds_hold`.

The host, in this order:

1. in the state `not_available`, refuses with `not_ready`, whatever the request;
2. answers a known `request_id` from its record (section 3) and stops;
3. refuses a new request when it is not ready, when the hold does not cover the purpose or the build
   exceeds its step, or when the context is not what its user approved;
4. **recomputes the outputs from the context by the template and compares them with `outputs`**,
   byte for byte and in order; any difference is `output_mismatch`;
5. selects inputs within the hold and reserves them;
6. builds, proves and signs for `target_height`, with `expiry_height` as stated and the fee within
   the rule; the transaction has the stated outputs in the stated positions, and besides them only
   change that returns to the wallet itself;
7. persists the signed bytes and the reservation in one durable step;
8. returns the result. It does not broadcast.

A build can take minutes. Section 11 has the waiting rules.

Result:

| Member | Type | Meaning |
|---|---|---|
| `tx` | bytes | the signed transaction in its network serialization |
| `txid` | transaction identifier | of `tx` |
| `fee` | amount | the transaction fee paid |
| `expiry_height` | height | as read from `tx` |

The node then validates `tx` itself (section 10), saves it, broadcasts it over its own chain
connection, and reports the outcome with sent (section 12).

```json
{"jsonrpc": "2.0", "id": 3, "method": "funding.build", "params": {
  "request_id": "5d2f…9e41:payment", "hold_id": "h-81c2", "purpose": "payment",
  "context": {"wallet_id": "w-5f0c", "chain_id": "arrr-main", "order_id": "b7c1…02aa",
              "swap_id": "5d2f…9e41", "protocol": "legacy", "role": "taker",
              "pay": {"asset": "ARRR", "amount": "1000000000"},
              "receive": {"asset": "KMD", "amount": "2500000000"},
              "protocol_fee": {"amount": "1287001", "address": "zs1…fee"},
              "own_pubkey": "039e…3499", "counterparty_pubkey": "031b…9da8",
              "secret_hash": "a4f9…7509",
              "payment_lock_time": 1798903600, "counterparty_lock_time": 1798907200},
  "template": "htlc_payment_1",
  "outputs": [{"kind": "script", "amount": "1000000000", "script": "a914…87"},
              {"kind": "data", "amount": "0", "script": "6a4c6b63…68"}],
  "validity": {"target_height": 4161186, "expiry_height": 4161226},
  "fee_rule": {"kind": "fixed", "amount": "10000"}}}
```

## 9. Outputs and templates

### 9.1 Output kinds

| `kind` | Members | Meaning |
|---|---|---|
| `script` | `amount`, `script` (bytes) | an output locked by the given script |
| `data` | `amount` (`"0"`), `script` (bytes) | a data-carrier output |
| `address` | `amount`, `address` (string), optional `memo` (bytes), optional `disclosure_key` (bytes, 32) | a payment to an address of the chain |

**The protocol names no pool.** It has no member for a pool, a note, a nullifier, an anchor or a
witness. Which of its funds the host spends is the host's matter, as long as the chain accepts them as
inputs of the stated outputs. Where an output pays an address, the address's own encoding says where
the value goes. A chain that adds or retires a pool changes the host's builder and the addresses in
use, not this protocol.

`memo` is the payload only; the host pads it as the chain's memo field requires. `disclosure_key` is
a key under which the output can be decrypted by whoever holds it, used where a third party has to
check the output.

### 9.2 Template `htlc_payment_1` (purpose `payment`)

From the context: `L` = `payment_lock_time` as four bytes, little-endian; `A` = `own_pubkey`; `B` =
`counterparty_pubkey`; `H` = `secret_hash` if it is 20 bytes, and RIPEMD-160 of it if it is 32 bytes.

The redeem script `R` is these 107 bytes:

```
63                  OP_IF
04 L                  push 4 bytes: the lock time
b1                    OP_CHECKLOCKTIMEVERIFY
75                    OP_DROP
21 A                  push 33 bytes: the payer's key (refund branch)
ac                    OP_CHECKSIG
67                  OP_ELSE
82                    OP_SIZE
01 20                 push 1 byte: 32
88                    OP_EQUALVERIFY
a9                    OP_HASH160
14 H                  push 20 bytes: the hash
88                    OP_EQUALVERIFY
21 B                  push 33 bytes: the receiver's key (claim branch)
ac                    OP_CHECKSIG
68                  OP_ENDIF
```

The outputs, in this order and with no other output that is not the wallet's own change:

| # | `kind` | `amount` | `script` |
|---|---|---|---|
| 0 | `script` | `pay.amount` | `a9 14 h 87`, where `h` is RIPEMD-160 of SHA-256 of `R` (a pay-to-script-hash output) |
| 1 | `data` | `"0"` | `6a 4c 6b R` (OP_RETURN, then `R` as one push of 107 bytes) |

The transaction's lock time field is 0. The layout was checked against two mainnet payments kept as
test fixtures in the node's repository (`mm2src/coins/z_coin/test-fixtures/arrr-htlc-payment-*.hex`).

### 9.3 Template `protocol_fee_1` (purpose `fee`)

One output:

| # | `kind` | `amount` | Other members |
|---|---|---|---|
| 0 | `address` | `protocol_fee.amount` | `address` = `protocol_fee.address`; `memo` = the 16 bytes of `swap_id` read as a UUID; `disclosure_key` = 32 bytes of value `07` |

The counterparty checks this output by decrypting it with the disclosure key, so the host builds it
with that key as the output's outgoing key and with no other output than its own change.

### 9.4 The shielded profile's parameters

| Parameter | Value |
|---|---|
| expiry | `expiry_height` = `target_height` + 40 |
| transaction fee | fixed; the node states it in `fee_rule` |
| spendable | funds the chain accepts as inputs of a transaction with a `script` output |
| finality of a built request | final at N = 2 confirmations (the block that holds the transaction is the first); expired when the wallet has scanned through `expiry_height` + M, M = 1, without the transaction and has checked that its inputs are unspent |

A transaction with `expiry_height` 140 can still be mined in block 140. Its request is resolved as
expired only when the wallet has scanned block 141. The node applies the same counts to its own saved
requests; that closes the node's record and frees nothing on the host's side (section 4).

### 9.5 Versions of a template

- A template's name ends in its version. The node names the template in every build, and describe
  lists the templates a host knows; the node asks only for a listed one.
- An output that has to change gets a new template with a new name (`htlc_payment_2`, for example,
  if a consensus upgrade of the chain changed the contract output). The calls, the other templates
  and the protocol version stay as they are.
- A swap keeps the template its first build used. A new template applies to swaps that start after
  both sides know it.
- The templates fix outputs only. How the host funds them (which funds, which proofs, where the
  change goes) is not part of a template, so a change on that side needs no new one.

## 10. What the node checks before it broadcasts

- `tx` parses, with the version and consensus branch of `target_height`, the stated `expiry_height`
  and lock time;
- every stated output is present in its position with the exact script, data and amount; for
  `htlc_payment_1` no other transparent output exists; for `protocol_fee_1` the output decrypts with
  the disclosure key to the stated address, amount and memo;
- the fee is within the rule, and `txid` and `expiry_height` of the result match `tx`.

A transaction that fails a check is not broadcast and the step fails. Its inputs stay reserved on the
host's side until the request is resolved, since signed bytes exist.

## 11. Waiting and repeats

| Call | The node waits | When no answer comes |
|---|---|---|
| status | 5 s *(draft)* | the host counts as not available |
| hold | 10 s *(draft)*, and never longer than the matching allows | the match is declined; the node releases by `request_id` |
| build | 15 min *(draft)* | the node repeats the same request, or asks with look up; it never builds the step under a new `request_id` |

- A session that ends while a build runs does not cancel the build. The host finishes and persists
  it, and the repeat in the next session returns it.
- After `validity_unacceptable` nothing was signed and the refused `request_id` is dead on the host
  (section 3), so the node may ask for the step again **under a new `request_id` with a new
  `validity`**, while the swap's own deadlines still allow the step.
  Whether a step may also be asked again after its transaction expired unmined is an open point
  (section 13); until it is agreed, the step then fails.
- The node broadcasts a built transaction again while it is neither mined nor expired; that needs no
  call.

## 12. Calls not defined in this draft

| Call | Purpose |
|---|---|
| describe | protocol versions and capabilities, `chain_id`, `wallet_id`, the profile and its parameters |
| balance | the `balance` part of status |
| receive address | an address of the host for swap proceeds and refunds, stored by the node |
| release hold | ends the steps of a hold that are not built, by `hold_id` or by the hold's `request_id`; built steps are not touched |
| look up | the request state of a build by `request_id`, with the bytes if built; never builds |
| sent | the node reports that the network accepted a built transaction |

Also for the next draft: the callback contract of the linked-library binding, and the recovery
document for every swap step after the first irreversible payment.

Not a call of this protocol: the deadline of the next step a running swap needs the node online for.
The host reads it from the node's own RPC (plan, "The deadline the node reports").

## 13. Open points of this draft

1. **The cipher suite and framing of section 2.4.** The pattern and the key are agreed; the suite,
   the prologue and the two-byte transport framing are proposals.
2. **The waiting times** of section 11 and the size limit of section 2.1, especially the longest
   build on a slow device.
3. **`valid_until` of a hold:** whether the host wants a release by time at all, and how long the
   unbuilt steps of a hold should live.
4. **The lag of `scanned_height`** behind the node's tip that still counts as ready.
5. **The memo of the fee output:** the host confirms that its builder can set a memo of 16 payload
   bytes and the fixed disclosure key on one output.
6. **The templates:** the host confirms the exact bytes of `htlc_payment_1` and `protocol_fee_1`
   against its builder, and that it can compare the recomputed bytes with the stated ones.
7. **`can_hold` and `can_build`** apart from `state`: whether a host needs them to differ.
8. **A step after an expired transaction:** whether the node may ask for a step again, under a new
   `request_id`, once the first transaction expired unmined. Since the host alone decides when that
   request is resolved, the new request could only be granted after the host has resolved the first.
   One block past the expiry is not enough for it: a reorganization of two blocks can still mine the
   first transaction at its expiry height. A second build would have to wait until the chain is
   final past the expiry height by the profile's N, or until the first transaction's inputs are
   spent elsewhere.
9. **`balance.pending`:** the host confirms that it can report it, and what exactly it counts (own
   change only, or also receipts from others that are not spendable yet).
10. **A consensus upgrade of the chain.** The protocol names no pool and versions its templates, so an
    upgrade changes the host's builder and, at most, a template. What the node needs to know from a
    host whose chain plans one, because it concerns the node's own transactions (claim and refund),
    is listed in the plan as H5: the activation height; whether today's outputs and spends stay
    valid; from which funds a transaction with a script output can be funded afterwards; whether the
    consensus branch changes, and what that means for a swap that runs across the activation; and
    which kind of receiving address the host will give.
