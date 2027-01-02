# Plan: lower TRON swap costs for TRC20 tokens

**Status:** planning — **Last reviewed:** 2027-01-02

> **Context.** TRON V1 swaps are on in `dev` since PR #679 (plan
> [`tron-swap-support`](tron-swap-support.md)). A swap call on TRON burns TRX for energy and bandwidth.
> For USDT-TRC20, a read-only check of mainnet on 2027-01-01 showed that most of that cost depends on
> things the node can choose or at least see in advance: whether a storage slot of the token is zero
> before the call, and whether an approval is needed. This plan collects what the node can do about
> it. The maintainer asked on 2027-01-01 for the standing approval rule, fee figures that know about
> zero slots, warnings at order time and at withdraw, and an operator note. A one-time operator
> action on the swap contract is described here too; it was decided on 2027-01-02 to send it ahead of
> the code (decision 6). On 2027-01-02
> the maintainer decided that TRON approves the maximum allowance, as the EVM swaps do (decision 2).
> The configurable allowance setting designed before that is kept as the parked plan
> [`token-swap-allowances`](token-swap-allowances.md).
>
> The figures below were measured on 2027-01-01 with read-only requests to TronGrid:
> `getchainparameters`, `getcontractinfo`, account reads and `triggerconstantcontract` simulations.
> Nothing was signed or sent.

## Goal

A TRC20 swap pays no energy that the node could have avoided, and the fee a user is shown before a
swap covers the real worst case. Where the cost depends on something only the user can change (which
address receives the token, and whether a balance is emptied), the node says so before it happens.

## Facts

**Prices (mainnet, 2027-01-01).**
- Energy costs 100 SUN per unit, so 10,000 energy is 1 TRX. Bandwidth costs 1,000 SUN per byte.
- Each account has 600 free bandwidth points per day, and a swap call takes about 415–445 bytes. So the
  first call of the day is free, and each further call burns about 0.42–0.45 TRX.
- A new account costs 1.1 TRX.

**The energy factor of a busy contract.** Energy spent inside the USDT-TRC20 contract is multiplied by
its current energy factor, which is at its maximum (×4.4). The swap contract has no factor.

**The zero-slot rule.** Writing a token balance or allowance whose current value is zero costs 15,000
energy more than writing one that is not zero, before the factor. For USDT that is 66,000 energy, or
6.6 TRX. Simulated on mainnet:

| USDT-TRC20 call | Energy | TRX |
|---|---|---|
| `transfer` to an address that holds USDT | 64,285 | 6.4 |
| `transfer` to an address that holds none (the swap contract held none until decision 6) | 130,285 | 13.0 |
| `approve` of the swap contract from a zero allowance | 99,764 | 10.0 |
| `approve` from a non-zero allowance to another non-zero value | 33,764 | 3.4 |
| `approve` to zero from a non-zero allowance | 33,764 | 3.4 |

USDT-TRC20 accepts a change from one non-zero allowance to another.

**The swap calls.** Measured for TRX on mainnet: a payment takes 47,663 energy and a claim 15,252.
The USDT calls below are estimated: the Nile figures for a test token, with the token's share scaled
by the factor, so take them within about 15 %.

| Call | The slot that is written | Energy | TRX |
|---|---|---|---|
| `erc20Payment`, the contract holds no USDT | the contract's balance, from zero | ≈170,000 | ≈17 |
| `erc20Payment`, the contract holds some USDT | the contract's balance, not zero | ≈105,000 | ≈10.5 |
| `receiverSpend`, the claimer holds USDT | the claimer's balance, not zero | ≈80,000 | ≈8 |
| `receiverSpend`, the claimer holds none | the claimer's balance, from zero | ≈146,000 | ≈14.6 |
| `senderRefund`, the payer still holds USDT | the payer's balance, not zero | ≈80,000 | ≈8 |
| `senderRefund`, the payer holds none | the payer's balance, from zero | ≈146,000 | ≈14.6 |

**The swap contract.**
- The mainnet deployment and the Nile deployment run byte-identical runtime code.
- Its only `transferFrom` pulls from the caller (`msg.sender`) into the contract. So an allowance
  given to the contract can be used only by the owner's own payments, never by another user of the
  contract.
- Its only transfers out go to the caller, for exactly the amount of a payment it holds in the
  "payment sent" state, which the same call then ends. So a token amount sent to the contract outside a
  swap can never leave it.
- The caller pays all the energy: `consume_user_resource_percent` is 100.

**Today's code** (`mm2src/coins/eth/tron/swap/send.rs`).
- A token payment first reads the allowance. When it is below the amount, the code approves exactly
  the amount, after an approval of zero if the allowance is not zero (CRD ch.21 D21.B6).
- After the payment the allowance is zero again, so every token payment pays a fresh approval (10 TRX
  for USDT). A short non-zero allowance pays 3.4 + 10 TRX.
- The payer's fee figure is the approval's dry run plus fixed estimates of 150,000 energy for the
  payment and 150,000 for the refund. The claimer's figure is a fixed 150,000.
- The worst real USDT path of a payer is about 416,000 energy: a fresh approval, a payment into a
  contract without USDT, and a refund to a payer without USDT. That is above its figure of about
  400,000. A claimer without USDT, at about 146,000, has no margin left under its 150,000.
- A send's `fee_limit` is its dry run plus 50 %. A call that reverts burns only what it used, and a
  dry run that reverts is never sent.
- A withdraw already prices its transfer by a dry run, so its fee includes the zero-slot cost of the
  recipient.

**The EVM swaps** (`mm2src/coins/eth/eth_impl.rs`, `mm2src/coins/eth/eth_swap_v2/mod.rs`). The legacy
and the version-two ERC20 payments approve the maximum value (`U256::max_value()`) whenever the
allowance is below what the payment needs. So each address approves each token for a swap contract
once. They send no approval of zero first.

**Staking is no help at this scale.** One staked TRX yields about 9.6 energy a day, so one USDT claim
needs about 8,500 TRX staked.

**Nile.** Its USDT clone (`TetherToken`) shows no energy factor, so a zero slot costs 15,000 energy
more there, not 66,000. Nile can prove the logic of every step below. The saving in TRX shows only on
mainnet.

## Decisions

1. **The approval rule.** When the allowance is below what the payment needs, dry run the approval of
   the new value (decision 2) first. The dry run succeeds only when it does not revert and returns
   true, because a TRC20 token may answer false without reverting. Send an approval of zero before it
   only when that dry run reverts or returns false. USDT-TRC20 needs no approval of zero, so a short
   allowance that is not zero costs one approval, not two.
2. **The maximum allowance** (the maintainer's decision of 2027-01-02). The new value is the maximum
   (`U256::max_value()`), for every TRC20 token, with no setting and no parameter, as the EVM swaps do.
   - An address then approves a token once. Every later payment pays no approval, which saves 10 TRX
     per USDT payment.
   - The allowance can be used only by the owner's own payments (see "The swap contract"). What it
     exposes is the whole token balance, to a defect of the contract.
   - Whether a token lowers an unlimited allowance at each `transferFrom` decides whether a payment
     also writes the allowance slot. Either way the slot never becomes zero in practice. The mainnet
     row of step 5 shows it for USDT-TRC20.
   - The options weighed before (the amount plus one unit, a standing allowance as an opt-in, no
     change) and the designed setting are in the parked plan
     [`token-swap-allowances`](token-swap-allowances.md).
3. **Fee figures that know the zero slots.** The payer's and the claimer's figures read the token
   balances of the addresses the calls will write: the contract for a payment, the payer for a refund,
   the claimer for a claim.
   - For the refund, the payer's balance is taken as it will be after the payment: today's balance
     minus the amount. A payer that pays its whole balance therefore counts as holding none.
   - For each balance that is zero, they add 15,000 energy times the chain's maximum energy factor
     (`getDynamicEnergyMaxFactor` of `getchainparameters`), not the token's current factor (the
     `energy_factor` of `getcontractinfo`). Both values are in units of 1/10,000: the multiplier is
     1 + value / 10,000, so today's 34,000 is ×4.4. The factor can rise between the quote and a refund
     hours later, and a refund short of energy is the costly failure. For USDT-TRC20 the two are equal
     today.
   - When the dry run of decision 1 reverts or returns false, the payer's figure counts both
     approvals: the dry run of the approval of zero, and an estimate for the approval from zero that
     follows. That one cannot be dry run before the zero has landed, so it is estimated as the zero
     approval plus 15,000 energy times the maximum factor. For USDT that gives 33,764 + 66,000 =
     99,764, the measured figure.
   - The fixed estimates stay as the floor.
4. **Warnings.**
   - At order time, when the address that would receive a TRC20 token holds none of it, the answer
     says that the claim costs about the stated amount of TRX more.
   - At withdraw, when the amount empties the sender's balance of that token, the answer says that the
     next receipt of the token at this address costs the zero-slot amount of decision 3 more, 6.6 TRX
     for USDT.
   Warnings never refuse an order or a withdraw.
5. **An operator note "lower TRON swap costs"** in the operator documentation:
   - trade a TRC20 token as the maker where possible: the DEX fee is the taker's, and a taker that
     pays with a TRC20 token sends the fee in one more token transfer, about 6.4–13 TRX for USDT;
   - receive a token at an address that already holds some of it;
   - never empty a token balance that will be used again;
   - keep a TRX reserve per address;
   - the operator action below.
6. **The one-time operator action** (decided 2027-01-02, sent as an operator action ahead of the
   code). Sending the smallest amount of USDT (one unit, 0.000001 USDT) to the mainnet swap contract
   once costs about 13 TRX. Afterwards every payment of every user saves about 6.6 TRX, and the amount
   stays in the contract for good. It needs no code, so it is sent before steps 1–4.

   **Sent on 2027-01-02** as an operator action: 0.000001 USDT-TRC20 to the mainnet swap contract
   `TGXVt3xLM4771cZii7uGMyWkhogSiykTUw`, transaction
   `6d6dad34cd70e741d05c268a99223807b81810cb3e57592879a78c1c4b2e0891`, block 89,395,804, result
   SUCCESS. It used 130,285 energy (100,635 of it the energy-factor penalty) and burned 13.0285 TRX,
   the figure of a transfer to an address that holds none. The contract's USDT balance was 0 before
   and 1 unit after. From then on a USDT payment into the contract writes a balance that is not zero;
   the mainnet row of step 5 checks the saving.

## Steps

Each step is its own pull request and stays green on its own.

1. **The approval rule and the maximum allowance** (decisions 1 and 2). Tests with a scripted node:
   no approval when the allowance covers the payment; an approval of the maximum when it is short; no
   approval of zero when that dry run succeeds; an approval of zero first when it reverts or returns
   false. Nile rows: a first token payment with its approval and a second one without, with their
   energy. The mainnet row of step 5 shows whether USDT-TRC20 lowers the allowance.
2. **Fee figures that know the zero slots** (decision 3). Tests for each written balance at zero and
   not zero, for a payment of the whole balance, for the two approvals after a failed dry run, and
   for the maximum factor read from the node. A Nile row compares the figure with the receipts.
3. **The warnings** (decision 4). Tests for both warnings and for their absence.
4. **The operator note** (decision 5), with the CHANGELOG and the compatibility documents.
5. **Mainnet check**, after steps 1–4: one USDT-TRC20 swap with the addresses chosen by decision 5,
   with the contract already holding the amount of decision 6.

## Effort

About 4–6 working days for steps 1–4, plus Nile rows.

## Not in this plan

- Energy rental services, and staking or delegating energy.
- A change of the swap contract.
- EVM tokens: the EVM family keeps its own approval rule (CRD ch.57 R57.5.3b).
