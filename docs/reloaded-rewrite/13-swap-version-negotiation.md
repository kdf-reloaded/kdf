# Chapter 13 -- Atomic-Swap Version Negotiation

**Status:** driving-spec

> **One-sentence claim:** the codebase shall carry a single-
> byte typed version tag on the two order-protocol messages
> that initiate an atomic swap, with three bound numeric
> values (`1` legacy, `2` trading-protocol-upgrade,
> `3` non-fungible-token-extended), with element-wise-
> minimum pair negotiation, and with the legacy value
> omitted on the wire so that nodes that pre-date the tag
> deserialise messages from version-aware nodes unchanged.

## 13.0 Executive Summary

The atomic-swap protocol carried on the wire is a five-stage
hash-time-locked-contract dance: taker fee, then maker
payment, then taker payment, then maker spend, then taker
spend. Without an explicit version tag on the messages that
initiate the dance, any future change to the protocol would
be a hard fork of the gossip overlay: nodes that pre-date
the change would simply fail to deserialise messages from
nodes that have adopted it.

This chapter binds the codebase's resolution: a typed
single-byte version tag on the two order-initiation messages
(the taker's order-request and the maker's reservation
reply), carried under three bound numeric values, omitted
from the wire when its value is the legacy default, with
element-wise-minimum pair negotiation so peers that
advertise different versions still complete a swap by
falling back to the lower of the two.

The single-byte choice over a richer capability-vector
shape is bound by the constrained consumer set at the time
of writing: a single legacy path, a single trading-
protocol-upgrade path, and a single non-fungible-token
extension of the upgrade path. The wrapper-struct shape
over a bare integer leaves room for additive capability
fields to land in the same on-the-wire envelope without
breaking peers that already accept the present
`{"version": N}` shape.

## 13.1 Subsystem Shape

The version negotiation layer has four behavioural surfaces:

| Surface                          | Effect                                                        |
|----------------------------------|---------------------------------------------------------------|
| Typed version-tag value          | Single-byte wrapper carrying the version number               |
| Bound numeric values             | Three fixed wire-stable values + default rule                 |
| Wire-shape on order messages     | Field on order-request + order-reservation; legacy omitted    |
| Negotiation function             | Pair-min, fixed at the order-request/reservation exchange     |

The version-tag value type, the bound numeric values, the
predicate set used at dispatch time, and the negotiation
function form one substrate. The wire-shape integration on
the two order-protocol messages is the other.

## 13.2 Typed Version-Tag Value

R1. **Single-byte wrapper.** The version tag shall be a
    typed wrapper around a single unsigned byte. The wire
    shape of the wrapper shall be a JSON object with a
    single `version` key whose value is the integer byte.

R2. **Additive-extension safety.** The wrapper-struct shape
    (rather than a bare integer on the wire) shall be
    preserved so that future additive fields (capability
    flags, etc.) can land inside the wrapper without
    breaking peers that already accept the present shape.

R3. **Predicate surface.** The wrapper shall expose
    predicate operations sufficient for the dispatcher to
    decide which swap path to invoke without exposing the
    underlying integer at the call site: at minimum
    `is_legacy`, `is_v2_or_higher`, and `is_nft_v2` (or
    equivalents in name).

## 13.3 Bound Numeric Values

R4. **Three bound values.** The chapter binds the
    following wire-stable values:

    | Value | Meaning                                          |
    |-------|--------------------------------------------------|
    | `1`   | Legacy: the pre-upgrade five-stage HTLC swap     |
    | `2`   | Trading-protocol-upgrade: the V2 state-machine   |
    |       | swap path bound by [Chapter 14](14-state-machine-runtime.md) |
    | `3`   | Non-fungible-token extension of value `2`        |

R5. **Legacy is the default.** The wrapper's default
    constructor shall return value `1`. Every code path
    that constructs a version tag without a specific value
    in mind shall rely on the default so that an
    unspecified-version code path cannot accidentally
    upgrade the wire format.

R6. **Numeric stability.** The three bound values shall not
    change meaning. A future protocol revision adds a new
    value above the highest in the table; it does not
    reassign an existing one.

## 13.4 Wire-Shape Integration

R7. **Two carrier messages.** The version tag is carried on
    exactly two messages of the order-protocol exchange:
    the taker's order-request message and the maker's
    order-reservation reply. The handshake-completion
    messages (taker-connect, maker-connected) do not carry
    the tag; by the time those are exchanged the
    negotiated version is already fixed by the prior
    request-and-reservation exchange.

R8. **Legacy is omitted on the wire.** The tag field on
    both carrier messages shall be serialised with
    omit-if-legacy semantics: a serialiser shall not emit
    the field when its value is the legacy default of R5.
    A deserialiser that does not find the field shall
    resolve it to the legacy default. This is the
    backward-compatibility hinge that lets a version-aware
    node and a pre-tag node interoperate without code
    changes on the pre-tag side.

R9. **Persisted-order parity.** The same field with the
    same omit-if-legacy serde behaviour shall be carried
    on the persisted-order types so that orders authored
    before the tag landed deserialise to legacy without
    operator intervention. The persistence layer round-
    trips the field unchanged alongside the order JSON.

R10. **Fixed at single point.** The negotiated value shall
     be fixed at the order-request / order-reservation
     exchange and shall not be re-negotiated later in the
     swap. A code path that mutates the tag after the
     order-match envelope is built shall be rejected as
     an attempted protocol downgrade.

## 13.5 Negotiation Function

R11. **Element-wise minimum.** The pair-negotiation
     function shall be the element-wise minimum of the
     two peers' advertised version values. A pair of
     legacy peers settles on legacy; a V2 peer matched
     with a legacy peer settles on legacy (the V2 peer
     falls back to the old protocol rather than failing
     the match, preserving the gossip overlay across the
     upgrade); a V2 peer matched with another V2 peer
     settles on V2; a non-fungible-token-extended peer
     matched with a V2 peer settles on V2.

R12. **Downgradability invariant.** R11's correctness
     depends on every future version being a clean
     downgrade target for every later version. Any
     introduction of a value that is not a strict
     downgrade of its successor invalidates R11 and
     requires the richer capability-vector approach
     deferred under D1.

R13. **Single dispatch predicate.** The dispatch decision
     "should the V2 state-machine path run?" shall reduce
     to a single predicate call on the negotiated version
     value (the `is_v2_or_higher` predicate of R3). The
     dispatcher shall not switch on the underlying byte.

> **Reloaded implementation status (informative).** This
> negotiation substrate ships in the reloaded baseline
> (placement: the swap-versioning module within the main swap
> crate). The negotiated value is the exact numeric minimum of
> the two advertised single-byte versions per R11 — a true
> pairwise minimum, not an approximation over independent
> sub-fields — and the legacy fall-back described in R11 is the
> direct consequence of taking that minimum, requiring no
> separate code path. The dispatch predicates `is_legacy`,
> `is_v2_or_higher`, and `is_nft_v2` (R3) and the
> legacy-returning default constructor (R5) are present as
> specified. The single-byte values bound by R4 are 1 (legacy),
> 2 (V2), and 3 (non-fungible-token-extended).

> **Pointer (2026-12-26, KDF Spec Reader; passed the KDF Dirty Gate
> on 2026-12-26, measure 0.03, attestation in chapter 18 §18.10).** At
> the rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02
> §2.15A, a negotiated V2 value of R11 is necessary for the V2
> machines but not sufficient: at swap start each side also requires
> that both coins of the pair belong to a family with V2 coin
> operations (a standard UTXO coin or an EVM-family coin, in any
> combination), and for every other pair it runs the legacy machines
> without a message, a decline or a change of the announced values.
> The Tendermint case and the rule that binds Reloaded for it are
> [Chapter 18](18-tendermint-ibc-htlc.md) R18.11.59 -- R18.11.61. No
> sentence of R11 or R13 is changed.

## 13.6 Tests

The version-negotiation substrate shall be covered by
unit tests including:

T1. **Default is legacy.** Constructing the wrapper via
    its default constructor produces the legacy value.

T2. **Round-trip through JSON.** A wrapper containing each
    of the three bound values serialises to the
    `{"version": N}` shape and deserialises back to an
    equal wrapper.

T3. **Missing-field defaults to legacy.** Deserialising an
    object that does not contain the `version` field into
    a struct whose tag field carries omit-if-legacy semantics
    resolves the tag to the legacy default.

T4. **Predicates classify correctly.** The legacy value is
    classified as legacy; the V2 and the non-fungible-
    token-extended values are both classified as V2-or-
    higher; only the non-fungible-token-extended value is
    classified as non-fungible-token-V2.

T5. **Pair-negotiation corners.** The pair-negotiation
    function shall return the minimum for each of the
    pairs `(1,1)`, `(2,1)`, `(2,2)`, `(3,2)`, `(3,1)`,
    and `(3,3)`.

T6. **Cancel-swap is not an mmrpc 2.0 method.** An authenticated
    mmrpc 2.0 request whose method is `cancel_swap` and whose
    `params` member is absent, an empty object, an object carrying a
    UUID-shaped member, or any other syntactically valid JSON value
    returns the dispatcher method-not-found error with HTTP status
    400.

T7. **Cancel-swap has no success response.** No syntactically valid
    mmrpc 2.0 `cancel_swap` request returns a `result` member. The
    response is always the dispatcher error path after ordinary
    authentication and request-envelope parsing have succeeded.

T8. **Cancel-swap does not mutate an active swap.** Given a running
    swap UUID that appears in `active_swaps`, invoking `cancel_swap`
    with that UUID in `params` returns the same method-not-found
    error; a subsequent `active_swaps` call still includes the UUID,
    and `my_swap_status` reports no cancellation-derived terminal
    event.

T9. **Cancel-swap scope is role- and version-uniform.** The same
    method-not-found result and no-mutation invariant hold for maker
    and taker roles, for legacy and version-two swap records, and for
    unknown, inactive, or already-finished UUIDs.

T10. **Cancel-swap is not order cancellation.** Invoking
     `cancel_swap` shall not remove maker orders, taker orders, or
     matched-order state. Existing order-cancellation RPCs remain the
     only order-control surface.

T11. **Cancel-swap has no legacy alias.** A legacy-envelope request
     named `cancel_swap` is not handled as a legacy method. If the
     request reaches the compatibility fallback into mmrpc 2.0, it
     still resolves to the same method-not-found result.

These eleven tests are the negotiation and active-swap control
contract; any implementation shall keep them passing.

## 13.7 Cross-Subsystem Integration

The negotiated version is consumed by the following
substrates:

- The state-machine runtime
  ([Chapter 14](14-state-machine-runtime.md)) is dispatched
  when the negotiated version is V2-or-higher per R13.
- The V2 UTXO swap path
  ([Chapter 15](15-swap-v2-utxo-path.md)), the V2 pre-burn
  output engine ([Chapter 16](16-swap-v2-pre-burn-output.md))
  and the V2 EVM swap path
  ([Chapter 17](17-swap-v2-evm-path.md)) are the
  coin-family implementations on top of the state-machine
  runtime.
- The legacy fee-routing engine
  ([Chapter 8](08-fee-routing-engine.md)) runs unchanged on
  the legacy version.
- The recent-swaps and stream-status surfaces expose the
  negotiated version as a top-level field so that
  consumers (GUIs, integrations) can branch on protocol
  level without inspecting the swap's internal payload.
- The active-swap status surfaces do not expose a swap-cancellation
  RPC. The non-method behaviour of the reserved-looking
  `cancel_swap` name is bound in §13.7A so clients do not confuse it
  with order cancellation or task cancellation.

R14. **Non-fungible-token outcome enum.** Where the
     non-fungible-token-extended path is dispatched, the
     dispatcher shall return a typed outcome enum with at
     minimum the variants "use NFT V2 path",
     "version mismatch (advertise maker+taker values)",
     and "no NFT contract configured", so callers can
     distinguish a downgrade decision from a
     mis-configuration. [Chapter 17 §17.9](17-swap-v2-evm-path.md#179-nft-variant)
     binds the concrete dispatch-decision interface, production
     call-site contract, and per-outcome behaviour for the EVM
     coin family — the only family the non-fungible-token-extended
     value currently applies to.

## 13.7A Non-Method `cancel_swap` Behaviour

R15. **No mmrpc 2.0 route.** The mmrpc 2.0 dispatcher shall not
     register `cancel_swap` as a callable method. A request with the
     standard mmrpc 2.0 envelope and method `cancel_swap` reaches only
     the generic dispatcher miss path after ordinary envelope parsing
     and authentication have succeeded.

R16. **Params have no schema or effect.** Because there is no
     `cancel_swap` handler, `params` is not decoded as a
     method-specific request. An absent `params` member, an empty
     object, an object carrying a UUID-shaped member, or any other
     syntactically valid JSON value in `params` shall not change the
     result.

R17. **Method-not-found error.** An authenticated, well-formed mmrpc
     2.0 `cancel_swap` request shall return the standard mmrpc 2.0
     error envelope with `error_type` equal to `NoSuchMethod` and
     HTTP status 400. There is no successful `cancel_swap` response
     shape.

R18. **Active and inactive UUIDs are equivalent.** A UUID supplied in
     `params` is not interpreted. Unknown UUIDs, inactive UUIDs,
     already-finished swap UUIDs, and UUIDs present in `active_swaps`
     all produce the same method-not-found result.

R19. **No running-swap cancellation.** A `cancel_swap` request shall
     not stop, abort, refund, remove, or otherwise advance a running
     swap state machine. The active-swap index, per-swap runtime
     tasks, and peer-to-peer swap-message channels shall remain as
     they were before the request, except for ordinary time-driven
     progress that would have happened without the request.

R20. **No persistence or status effect.** A `cancel_swap` request
     shall not append a swap event, mark a swap finished, alter the
     persisted swap record, or alter the response of
     `my_swap_status`, `my_recent_swaps`, or `active_swaps` except
     for ordinary time-driven progress that would have happened
     without the request.

R21. **Not order cancellation.** `cancel_swap` shall not cancel,
     remove, or amend maker orders, taker orders, matched-order
     reservations, or orderbook entries. Order cancellation remains
     limited to the order-control RPCs specified outside this
     subsection.

R22. **Legacy and swap-version scope.** The legacy flat dispatcher
     shall not expose `cancel_swap` as a method alias. If a
     legacy-style request falls through to mmrpc 2.0 compatibility
     handling, it still resolves to `NoSuchMethod`. The absence of
     `cancel_swap` applies uniformly to legacy swap records,
     version-two swap records, maker roles, and taker roles.

> **Upstream status (informative).** The analysed upstream corpus
> contains active-swap listing and status surfaces, but no shipped
> active-swap cancellation RPC. This chapter therefore binds the
> non-method behaviour above until a future chapter explicitly
> specifies cancellable swap states and a public cancellation method.

## 13.7B Reference Behavior at Swap Start: Tags on Orders, Mixed Pairs, Restarts, Order-Message Members (KDF Spec Reader 2026-12-26; passed the KDF Dirty Gate 2026-12-26)

> **Status note (2026-12-26, KDF Spec Reader; passed the KDF Dirty Gate
> on 2026-12-26, measure 0.03; attestation in §13.12).** This note records what the rows `v2.6.0-beta` and
> `v3.0.0-beta` of [chapter 02](02-baseline-state.md) §2.15A do with the
> version tag of this chapter when an order is made and when a swap
> starts. The two rows behave alike in every item below. The baseline
> anchor has no tag at all (V1). The reading was of source only; nothing
> here was observed on a running node. No existing sentence of this
> chapter is changed. The paragraph after item 3.3 corrects R11, and
> items 6.1 and 6.2 correct R1, R3 and R14, by addition.
>
> **1. Which tag a node puts on its order messages.**
>
> 1. *The node setting, read when the order is made.* A new order gets
>    the tag `2` when the node's startup configuration has
>    `use_trading_proto_v2` set to the JSON value `true`. It gets `1`
>    otherwise: when the key is missing, when it is `false`, and when it
>    is not a boolean. This holds for taker orders (`buy`, `sell`) and
>    for maker orders (`setprice` and every other path that makes a maker
>    order). The default, with the key absent, is therefore legacy.
> 2. *No per-coin test.* The tag does not depend on the coins of the
>    order. It does not look at whether a coin's family has a version-two
>    swap, whether an EVM coin was activated with version-two contracts,
>    or whether a coin is an NFT.
> 3. *Request and reservation.* The taker's `TakerRequest` carries the
>    taker order's tag. The maker's `MakerReserved` carries the maker
>    order's own tag. It is not computed from the request, and the maker
>    sends it whatever tag the request has. A taker order that is turned
>    into a maker order when it is not filled keeps its tag.
> 4. *The value `3` is never put.* No order, request or reservation at
>    these rows carries `3`.
> 5. *A published maker order says nothing about versions.*
>    `MakerOrderCreated`, the order-update message, the
>    order-cancellation message and the keep-alive message carry no tag.
>    A taker learns the maker's tag only
>    from the reservation, after it has sent its request.
> 6. *The setting's other effect.* With the setting `true`, activation of
>    an EVM platform coin that can trade through the mmrpc 2.0 platform
>    route requires `swap_v2_contracts`
>    ([chapter 35](35-evm-v2-activation-rpcs.md)). The legacy `enable`
>    route binds no version-two contracts, whatever the setting says. An
>    EVM coin activated that way is not kept from version-two swaps (item
>    3.2); item 4.3 says what happens to such a swap.
>
> **2. Wire form of the tag.** On the gossip wire the order and match
> messages are positional MessagePack arrays
> ([chapter 32](32-orderbook-p2p-and-trie.md) R-W2a). The tag is the last
> member of `TakerRequest` and of `MakerReserved`, right after the two
> protocol-information members (base coin, then rel coin), and it travels
> as a one-element array that holds the integer. It is left out when it
> is `1`, and a receiver that finds no member there reads `1`. The two
> protocol-information members are optional too and are left out when
> unset. A node at these rows always sets both, so the tag sits at a fixed
> position. A sender that put a tag other than `1` but left out a
> protocol-information member would place the tag where the receiver
> reads protocol information. Requirement: a node of this project that
> sends a tag other than `1` MUST send both protocol-information members
> before it. In a persisted order the tag is the JSON object
> `{"version": N}` of R1, left out when it is `1`; a missing member reads
> as `1` (R9).
>
> **3. What decides the protocol of a swap.** Nothing is decided at match
> time. Neither side looks at the tags, or at whether the coins have a
> version-two swap, when it answers a request or a reservation. The
> protocol-information checks of
> [chapter 59](59-legacy-ordermatch-negotiation.md) R59.3.2 and R59.4.3
> do not look at the tag. Each side decides when it starts the swap, on
> its own: the maker when it accepts `TakerConnect`, the taker when it
> accepts `MakerConnected`.
>
> 1. If either of the two tags is exactly `1`, the side runs a legacy
>    swap ([chapter 51](51-legacy-v1-swap-state-machine.md)). On the maker
>    side the two tags are its order's own tag and the request's tag; on
>    the taker side they are the reservation's tag and its own request's
>    tag.
> 2. Otherwise, if each of the two coins is either a coin of the standard
>    UTXO family or an EVM coin (a platform coin or a token), the side
>    runs the version-two machines
>    ([chapter 52](52-swap-v2-state-machine.md)).
> 3. Otherwise the side runs a legacy swap. This covers every other
>    family, among them QTUM and QRC20 coins, BCH and SLP tokens, shielded
>    coins, Tendermint coins and tokens, Lightning, Sia and Solana.
>
> A pair therefore falls back to the legacy protocol and is never refused
> for its tags or for missing version-two support. The rule is not a
> numeric minimum, which corrects R11 by addition: a tag counts as legacy
> only when it is exactly `1`, and any other value, `0` or a value above
> `3` included, counts as "not legacy". For the values `1` and `2` that
> the reference sends, the result is the one R11 gives.
>
> 4. *Each side decides alone.* Both sides normally decide alike, because
>    they see the same two tags and their coin configurations give the two
>    coins the same families. When they do not (for example, the two coin
>    configurations give a coin different protocols), one side runs the
>    legacy protocol and the other the version-two one, on different
>    topics. Neither hears the other, and each ends at its negotiation
>    receive budget with nothing committed (chapter 51 R11, chapter 52 R13
>    and R25).
> 5. *What the swap stores.* A version-two record stores in
>    `swap_version` the side's own tag (chapter 52 §52.10A item 2), not a
>    computed pair value. The swap-status answers return that member.
>
> **4. Refusals and restarts.**
>
> 1. *No refusal of a fresh version-two start.* The setting is read only
>    when an order is made (item 1.1). It is not read again at match time
>    or at swap start. When the setting changed after an order was made,
>    the order keeps its tag, and item 3 decides from the tags as they
>    are: the reference starts a version-two swap where both tags are not
>    legacy and the coins qualify, even if the node's current setting is
>    `false`, and never refuses such a start for that reason.
> 2. *Orders keep their tag across a restart.* Saved maker and taker
>    orders are loaded at startup with the tag they were saved with; the
>    tag is not recomputed from the setting. A node restarted with a
>    changed setting keeps matching its earlier orders with their earlier
>    tags and gives the new tag only to new orders. An order update keeps
>    the tag.
> 3. *No switch to legacy after the choice.* Once item 3.2 selected the
>    version-two machines, a failure of a later step ends that swap in its
>    own abort or refund path (chapter 52, the status note of 2026-12-26
>    after R5). The swap is not started again as a legacy swap. An EVM
>    coin without version-two contracts (item 1.6) fails at the first step
>    that needs the contract: the send of its own payment (abort, nothing
>    of its own committed) or the validation of the counterparty's
>    payment.
> 4. *Unfinished version-two swaps resume whatever the setting says.* The
>    resume of a saved version-two swap does not read the setting.
>
> **5. Members of the order messages other than protocol information.**
>
> 1. *Members.* `TakerRequest` carries, in this order: base ticker, rel
>    ticker, base amount, rel amount, action, request identifier, the
>    match-by constraint and the confirmation settings, then the two
>    protocol-information members and the tag. `MakerReserved` carries
>    base ticker, rel ticker, base amount, rel amount, the taker request's
>    identifier, the maker order's identifier and the confirmation
>    settings, then the two protocol-information members and the tag.
>    `MakerOrderCreated` carries the order identifier, base and rel
>    tickers, price, maximum and minimum volume, creation time,
>    confirmation settings, message time and pair trie root, then the two
>    protocol-information members. The order-update message carries the
>    order identifier, optional new price, maximum and minimum volume,
>    message time and pair trie root, and in its newer form the optional
>    confirmation settings as a seventh member. The keep-alive message
>    carries no per-order member besides the trie roots. The confirmation
>    settings are the four values base confirmations, base notarization,
>    rel confirmations and rel notarization.
> 2. *Unknown members.* A member appended at the end of
>    `MakerOrderCreated`, the order-cancellation message, the keep-alive
>    message, `TakerRequest`, `MakerReserved`, `TakerConnect` or
>    `MakerConnected` is ignored (chapter 32 R-W2a). The order-update
>    message is the exception:
>    a reader tells its two forms apart by their member count (six, or
>    seven with the confirmation settings), so a message with one further
>    member matches neither form and is not decoded. A member inserted
>    before the end, or a member of another type, makes any of these
>    messages undecodable. A message that does not decode is dropped: it
>    is not processed, not relayed to other peers, and only logged.
> 3. *Options that change how a swap reads the chain.* The one per-order
>    input of this kind is the confirmation settings. They set how many
>    confirmations each side waits for on each coin and whether it waits
>    for notarization, and their notarization flags also feed the lock
>    duration (chapter 51 §51.6K R122, R123). No order or swap member
>    chooses nodes, an evidence policy, the confirmation-order policy of
>    chapter 52 R20 and R30 (fixed at these rows, chapter 52 note after
>    R20), or anything else about the chain reads. Price, volumes, action
>    and the match-by constraint do not change how a swap reads the chain.
>
> **6. R1, R3 and R14 at the reference.**
>
> 1. *R1.* The JSON object `{"version": N}` is the persisted form. On
>    the gossip wire the tag is the one-element positional array of item
>    2.
> 2. *R3 and R14.* The reference has one test on the tag: exactly `1` or
>    not. It has no NFT test and no NFT outcome of the kind R14 describes
>    on the order path; it never dispatches the value `3`. An EVM NFT
>    coin that reaches the fungible version-two machines through item 3.2
>    is refused by the coin as unsupported when a payment of that coin is
>    sent or validated. R3's NFT predicate and R14's outcome type are
>    Reloaded-original (chapter 17 §17.9).

> **Status note (2026-12-28, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-26).** *The tag and the choice at start in this
> project, first step: pairs of two standard UTXO coins.* This note
> records sections 3 items 1 to 3 and 7, and section 4 step 1, of plan
> [`v2-swap-start-path`](../plans/v2-swap-start-path.md). No sentence of
> the note above is changed.
>
> 1. *The tag of a new order.* A new maker order and a new taker request
>    get the tag `2` only when the startup configuration has
>    `use_trading_proto_v2` set to the JSON value `true` and this node can
>    run a version-two swap for the pair. In this step that means both
>    coins are standard UTXO coins and the node is not a WebAssembly
>    build. Every other order gets `1`. This differs from item 1.2 and is
>    compatible: a reference peer runs a legacy swap when either tag is
>    `1` (item 3.1). The reservation and a taker order turned into a
>    maker order carry their tags as item 1.3 states.
> 2. *The choice at start.* Each side decides as item 3 states, with two
>    refusals, both before anything moves; a refused start writes no
>    record, sends no swap message and is logged.
>    1. A tag other than `1` or `2`, on either side, is refused, also
>       against an order whose tag is `1`. No reference peer sends such a
>       tag, so no reference peer meets this refusal.
>    2. A pair with two tags `2` that item 3.2 sends to the version-two
>       machines is refused when this node cannot run that swap. In this
>       step that is every pair with an EVM coin of the ETH platform or
>       its tokens.
>
>    Every other family runs a legacy swap, as item 3.3 states; TRON
>    coins are among them. A changed setting does not change the choice,
>    and a version-two swap that failed is never run again as a legacy
>    one.
> 3. *The protocol-information members.* A request or a reservation whose
>    tag is not `1` and that lacks a protocol-information member is sent
>    with the tag `1` and a warning in the log, which meets the
>    requirement of item 2. This node always sets both members.

> **Pointer (2026-12-28, KDF Spec Reader; passed the KDF Dirty Gate on
> 2026-12-28, measure 0.02).** Item 3.2 of the note of 2026-12-26 tests
> the coin family only. At the reference rows a version-two start with an
> EVM coin is also not refused for a hardware-wallet signer, whose run
> then stops abruptly before any transaction, nor for a configured
> version-two contract address that holds no code, which is never
> checked. See [chapter 17](17-swap-v2-evm-path.md) R17.10.5 and
> R17.10.6. No sentence of this chapter is changed.

> **Status note (2026-12-28, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-28).** *Version two only between nodes of this
> project.* A version-two swap starts only when both sides are nodes of
> this project that can run it. With any other peer -- the reference, or
> an older release of this project -- the match runs the legacy swap.
> The reference's version-two swap is not a compatibility target. No
> sentence of the notes above is changed; the status note of 2026-12-28
> above gains the conditions below.
>
> 1. *The signal.* Each coin's protocol information carries the
>    capability key `swap_v2_1` exactly when this node can run a
>    version-two swap with the coin, by the conditions of item 1 of the
>    status note above ([chapter 59](59-legacy-ordermatch-negotiation.md),
>    status note of 2026-12-28 at the end of §59.4A). No order message
>    gains a member, so item 5 is untouched.
> 2. *The request.* A taker request goes out with the order's tag `2`
>    only when every order of another node in this node's order book that
>    the request can match, by its coins and its `match_by`, declares the
>    key for both coins, and there is at least one. An order named in
>    `match_by` that the book does not hold counts as one without the
>    key. Otherwise the request carries `1`. The order keeps its own tag,
>    so a taker order turned into a maker order carries `2`.
> 3. *The reservation.* A maker answers with its order's tag only when
>    the request carries `2` and declares the key for both coins and the
>    maker declares the key for both coins itself. Otherwise it answers
>    with `1`, so a saved order with the tag `2` on a node that no longer
>    runs version two is answered with `1`.
> 4. *The taker's selection.* A taker whose request carried `2` does not
>    connect a reservation with the tag `2` that lacks the key for either
>    coin, as after a declined acceptance check (chapter 59 R59.4A.5 and
>    R59.4A.6). A taker whose request carried `1` handles every
>    reservation as before, and its swap is legacy.
> 5. *The choice at start.* Item 3 of §13.7B and item 2 of the status
>    note above hold with one more condition: version two also needs the
>    other side's message to declare the key for both coins (the request
>    for the maker, the reservation for the taker). Otherwise the swap is
>    legacy. A tag other than `1` or `2` is still refused first.
> 6. *Not a security boundary.* The key only keeps a peer of another
>    implementation, or of an older release, on the legacy swap. A peer
>    can declare it without running version two; nothing in the
>    version-two machines relies on it.
>
> A taker order saved before this change loads as one whose request did
> not offer version two.

## 13.8 Invariants

| Invariant                                                | Bound by  |
|----------------------------------------------------------|-----------|
| Single-byte typed wrapper with `{"version": N}` shape    | R1        |
| Three bound numeric values: 1, 2, 3                      | R4        |
| Default constructor returns legacy (= 1)                 | R5        |
| Tag carried on order-request + order-reservation only    | R7        |
| Legacy omitted on the wire; missing field = legacy       | R8        |
| Field round-tripped on persisted orders                  | R9        |
| Negotiation fixed at the request/reservation exchange    | R10       |
| Element-wise-minimum pair negotiation                    | R11       |
| Dispatch reduces to single predicate                     | R13       |
| `cancel_swap` is not an mmrpc 2.0 method                 | R15, R17  |
| `cancel_swap` has no parameter schema or success response | R16, R17  |
| `cancel_swap` treats active and inactive UUIDs equally   | R18       |
| `cancel_swap` does not mutate runtime or persisted status | R19, R20  |
| `cancel_swap` does not cancel orders                     | R21       |
| `cancel_swap` has no legacy alias                        | R22       |

## 13.9 Deferred Work

D1. **Capability-vector negotiation.** R11's element-wise-
    minimum is a single-axis ordering. If a future
    protocol revision introduces a capability that is not
    strictly subsumed by later versions, the negotiation
    substrate shall be extended to a capability-vector
    form (each peer advertises a set; the substrate
    negotiates the intersection). Not in scope at the time
    of writing.

D2. **Wire-tag in the order-match envelope itself.** The
    tag presently rides on order-protocol messages, not
    on the persisted match envelope's wire-shape footer.
    Adding a tag to the envelope footer would let an
    inspector reconstruct the negotiated version from a
    persisted envelope alone without traversing back to
    the original request/reservation. Not in scope at the
    time of writing.

D3. **Anti-downgrade challenge.** R10 prohibits mutation
    after the order-match envelope is built but does not
    cryptographically prevent a manipulated re-broadcast.
    A signed-tag mechanism would close this gap; it is
    not in scope at the time of writing.

## 13.10 External References

- The publish-subscribe overlay over which the order-
  protocol messages travel; the per-network-id scoping is
  bound by [Chapter 6](06-network-id-seed-node.md) and
  the substrate by [Chapter 28](28-libp2p-modernization.md).
- The published JSON serialisation framework's
  omit-if-default and field-default attribute semantics,
  on which R8's backward-compatibility hinge depends.
- The hash-time-locked-contract atomic-swap protocol that
  the version tag governs the dispatch of.
- [Chapter 59](59-legacy-ordermatch-negotiation.md) — the
  negotiation loop that carries this chapter's version tag
  on its first two messages (ch. 59 §59.2, R59.4.3) and
  that performs the per-side protocol-support and
  lock-duration checks alongside it (ch. 59 R59.4.5).

## 13.11 Baseline Verifications

The following are verifiable from the baseline state defined
in [Chapter 02](02-baseline-state.md), commit
`c1d46c0c1592faa0860f704008b2b2381bc3840f`:

V1. The baseline tree carries no version-negotiation
    substrate. Verifiable by tree-wide
    `git grep -E 'SwapVersion|swap_version|swap_versioning'`
    against the baseline; matches are zero.

V2. The baseline order-protocol message shapes carry no
    version-tag field. Verifiable by inspection of the
    baseline order-protocol message types.

V3. The five-stage HTLC swap dance is present at the
    baseline and is exactly the protocol the legacy value
    `1` of R4 names; this chapter does not introduce a new
    swap protocol, only the version-tag substrate that
    allows additional swap protocols to coexist with the
    legacy one in the same gossip overlay.

## 13.12 Provenance Footer

- *Status:* driving-spec.
- *Version:* v2.
- *Verified against:* baseline commit
  `c1d46c0c1592faa0860f704008b2b2381bc3840f`; absence of
  the version-negotiation substrate at baseline verified
  via tree-wide `git grep`; absence of a version-tag field
  on the baseline order-protocol messages verified by
  inspection of the baseline message types; the
  publicly-documented JSON serialisation attribute
  semantics (omit-if-default, field-default) that R8
  relies on; the publicly-documented hash-time-locked-
  contract atomic-swap protocol that the legacy value of
  R4 names; current upstream mmrpc 2.0 and legacy dispatcher
  surfaces for the absence of a `cancel_swap` route; the
  upstream analysis corpus for the absence of a shipped
  active-swap cancellation contract.
- *Forbidden corpus:* consulted for upstream parity of the
  `cancel_swap` surface only; no source text, private helper
  structure, log strings, or internal decomposition copied.
- *KDF Spec Reader addition of 2026-12-26 (passed the KDF Dirty Gate on
  2026-12-26, measure 0.03, no leak findings, reference-state check
  clean, in one pass with the chapter 51, 52 and 59 additions of that
  date; scope attestation in chapter 52 §52.16):* §13.7B. Forbidden-class input taken, under the chapter-01
  two-team procedure, for the version tag on orders, requests and
  reservations, the setting that selects it, the choice between the
  legacy and the version-two machines at swap start, the persistence of
  the tag in saved orders, and the members and decoding of the order
  messages, at the rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02
  §2.15A (compared by difference; no change for this subject). Also
  used: the public JSON-serialisation library's documented decoding of
  untagged enumerations (member-count matching), confirmed in that
  library's published source. No source text, private helper structure,
  log or error string, or internal decomposition was copied; the names
  given are public RPC, configuration, activation-member and wire
  message names. No sentence of the chapter is changed.
- *Reloaded-original addition (2026-12-28): the status note *Version two
  only between nodes of this project* at the end of §13.7B.* It records the
  maintainer's decisions of 2026-12-28. Written from this repository's own
  order-match and swap-start code. The forbidden corpus was not consulted,
  and it needs no Dirty Gate pass. No cleared sentence was edited.
