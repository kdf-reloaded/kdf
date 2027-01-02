# Plan: a configurable allowance for token swaps

**Status:** parked (designed 2027-01-02; the node approves the maximum instead) — **Last reviewed:** 2027-01-02

> **Context.** Before a token payment, a swap contract needs an allowance from the paying address. On
> 2027-01-02 the maintainer decided that TRON approves the maximum possible value whenever the
> allowance is short, as the EVM swaps already do (plan [`tron-swap-costs`](tron-swap-costs.md),
> decision 2). The setting below was designed before that decision, as a way to give less than the
> maximum. It is parked, not dropped, so that it can be taken up if a smaller allowance is wanted later.

## Facts

- **EVM today.** The legacy and the version-two ERC20 payments approve `U256::max_value()` whenever the
  allowance is below what the payment needs (`mm2src/coins/eth/eth_impl.rs`,
  `mm2src/coins/eth/eth_swap_v2/mod.rs`). So each address approves each token for a swap contract once,
  and no approval of zero is sent.
- **Ethereum USDT** refuses a change from one non-zero allowance to another: an approval of zero must
  come first. Under today's rule this does not arise, because an unlimited allowance does not become
  short. Under this plan it does, whenever a residual is topped up.
- **TRON.** USDT-TRC20 accepts a change from one non-zero allowance to another. An approval from zero
  costs about 10 TRX, and from a non-zero value about 3.4 TRX (plan `tron-swap-costs`, Facts).
- **What an allowance exposes.** The swap contracts pull only from the caller, so an allowance can be
  used only by the owner's own payments. What it exposes is the allowed amount, to a defect of the
  contract.

## Design

1. **One list in `MM2.json`** (working name `token_swap_allowances`), for every token family (EVM and
   TRON). Each entry has the match fields `platform`, `coin` and `swap_contract`, and an amount. Each
   match field holds one value or a list of values, or is left out to match any value.
2. **The highest matching amount wins.** An entry only grants: it can raise the allowance, never lower
   it below what a payment needs, and never refuse a swap.
3. **The one-unit residual.** A top-up sets the allowance to what the payment needs plus one unit, or
   to the winning entry's amount when that is higher. The unit that is left keeps the allowance slot
   from becoming zero, so the next approval is the cheaper change from a non-zero value.
4. **Bound to the swap contract.** An entry with `swap_contract` applies only to that contract. A
   changed contract address in the coins file then gets no allowance from an old entry.
5. **A warning at start.** For each entry that leaves out `swap_contract` or `coin`, the node logs a
   warning at start: such an entry also grants to contracts or tokens that are added to the coins file
   later.
6. **Tokens that refuse a non-zero change** get an approval of zero before the top-up, under the
   dry-run rule of plan `tron-swap-costs` decision 1. On EVM this needs the same rule.

## Open when this plan is taken up

- Whether the default without a matching entry becomes "what is needed plus one unit", or stays the
  maximum, with entries then acting as a cap. The design above assumes the former. The second reading
  would need item 2 to change.
- Whether an entry's amount is in the token's display units or in its smallest unit.

## Not in this plan

- Energy rental, staking and delegating energy (plan `tron-swap-costs`, "Not in this plan").
