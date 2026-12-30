# Plan: withdraw to Taproot addresses

**Status:** planning — **Last reviewed:** 2026-12-30

**CRD:** ch.38 §38.6.2 (R38.6.2 refuses such a withdraw today). Target: 0.7.0.

> **Context:** written on 2026-12-30. A withdraw to a Taproot address (witness version 1, `bc1p…`) is refused: the
> address does not decode, and the answer is "Invalid address". Wallets and exchanges hand out such addresses more
> and more, so a user cannot pay them from this node. This plan adds sending to them. It does not add spending
> from them or receiving on them.

## 1. Scope

In:

- `withdraw` and `task::withdraw` of a UTXO coin accept a Taproot destination and pay to it from the coin's
  usual inputs.
- `validateaddress` answers that such an address is valid, for a coin that sends to it.
- The transaction history shows the address of a Taproot output that the node paid.

Out, each refused with its own clear error where a Taproot address can reach it:

- Taproot as the node's own address or address format, Taproot inputs, and anything that signs for a Taproot
  output.
- Swaps: no swap address is a Taproot address.
- `convertaddress` from or to a Taproot address, and message verification against one.
- The watched address of the balance stream: watching an address is receiving on it.
- QRC20 tokens and Qtum delegation: they turn the address into a 20-byte hash for a contract call, which a
  Taproot address does not have.
- Witness versions 2 to 16. They stay refused, as today.

## 2. Starting point (dev at 0.7.0-alpha.1)

- The segwit address decoder (`kdf_keys`, `segwit.rs`) refuses every witness version but 0. The address parser
  of a UTXO coin then drops that reason and answers "Invalid address".
- The decoder reads the checksum form (Bech32 or Bech32m) and does not compare it with the witness version.
  BIP-350 asks for Bech32 with version 0 and Bech32m with every other version.
- An address value holds a 20-byte or a 32-byte hash and the format "segwit", but no witness version. A 32-byte
  program is always written as a version-0 script hash. This is the wrong encoding that R38.6.2 guards against.
- Scripts are recognized already: a version-1 output with a 32-byte program has its own script type, and a
  verbose transaction with such an output parses. No address is derived from it.
- The size of a transaction is taken from its built outputs, so an output of another length needs no new
  estimate. The least output value is the coin's dust setting.
- A hardware wallet gets the destination as an address string and builds the output itself.

## 3. Design

1. **Decoding.** The decoder accepts witness version 1 with a 32-byte program and the Bech32m checksum. It
   refuses version 0 with Bech32m and version 1 with Bech32, as BIP-350 asks. Any other version and any other
   program length of version 1 are refused with an error that names them.
2. **The address value carries the witness version.** A version-1 program is a kind of its own, not a 32-byte
   script hash, so no code path can write it as a version-0 script. Every place that matches on the kind of an
   address is then visited at compile time, and each one either handles the new kind or refuses it.
3. **The output script** is `OP_1` and the 32-byte program. The encoder writes the address back with Bech32m,
   for the history.
4. **A coin opts in.** On a chain where witness version 1 is not active, an output to such an address is not
   protected by a key. So a coin sends to Taproot addresses only when its entry has `segwit` on, a
   `bech32_hrp`, and the new key `taproot_send`, which says that the chain has witness version 1 active
   (default off; decision 1). Without the key the withdraw is refused with an error that says so, and
   `validateaddress` answers that the address is not valid, with a reason such as "Taproot addresses are not
   enabled for this coin" in place of the bare "Invalid address" (decision 2).
5. **Where the address is accepted.** Only the destination of a withdraw and `validateaddress`. The paths of
   section 1's "Out" list refuse the new kind by name.
6. **Fee and size.** A Taproot output is 43 bytes, as a version-0 script-hash output is. A test pins the size
   and the fee of a withdraw to one, with a legacy sender and with a segwit sender. The coin's dust setting
   stays the least output value.
7. **Hardware wallets.** The device needs a firmware that knows Bech32m. A withdraw from a hardware wallet to
   a Taproot address is enabled only after a row with the Trezor emulator of the lab passes; until then it is
   refused with its own error. The row is part of 0.7.0 (decision 3).

## 4. Coins

- **BTC first**, with its test networks (`tb1p…`, `bcrt1p…`): PR 2 below.
- **Other segwit coins one by one**, each only after the activation of witness version 1 is checked in the
  chain's own source and on its chain. The shared coins file has about 50 prefixes with segwit on; most of
  these chains were not checked. LTC and GRS are checked next (decision 1).
- **Checked and not included: RIN.** Its chain parameters define the Taproot deployment with a start height
  that the chain has not reached.
- A coins-file entry gets the key only with such a check named in its PR.

## 5. Steps

1. **This plan.**
2. **CRD note and code, BTC.** A dated note after R38.6.2 that states the new rule as a rule of this project;
   the cleared text stays as it is. An entry in `RELOADED_VS_GLEEC.md`: the reference refuses such a withdraw.
   The code of section 3 items 1 to 6, with tests:
   - the valid and the invalid address vectors of BIP-350, for the main, test and regtest prefixes;
   - version 0 with Bech32m and version 1 with Bech32 are refused;
   - the output script of a known Taproot address, byte for byte;
   - a 32-byte version-0 address still gives a version-0 script;
   - size and fee of a withdraw to a Taproot output;
   - a coin without the key refuses the withdraw and reports the address as not valid;
   - each path of the "Out" list refuses a Taproot address.

   Built in PR #NNN (rule R38.6.2a). No coins entry carries the key before step 3.
3. **Lab row.** A send on a Bitcoin regtest node to a `bcrt1p…` address of that node: the node accepts the
   transaction, a block confirms it, and the node's wallet sees the output as its own. Then the key in the BTC
   entries of the shared coins file.
4. **Hardware wallet row** (section 3 item 7) with the Trezor emulator of the lab, in 0.7.0. When it passes,
   the refusal of item 7 is taken out.
5. **Further coins**, each with its check (section 4).

## 6. Decisions

Maintainer, 2026-12-30:

1. A coin opts in with the key `taproot_send` in the coins file, default off. No list inside the program. BTC
   is first; every other coin gets the key only after a check of its own source, LTC and GRS next; RIN is not
   included.
2. For a coin without the key, `validateaddress` answers that a Taproot address is not valid, with a reason such
   as "Taproot addresses are not enabled for this coin" in place of the bare "Invalid address".
3. The hardware wallet row is part of 0.7.0, with the Trezor emulator of the lab. A withdraw from a hardware
   wallet to a Taproot address is enabled once that row passes.

## 7. Risks

- **A coin opted in by mistake.** A send to a Taproot address on a chain without active witness version 1 can
  be lost. The check of section 4 and its mention in the PR are the guard; the default is off.
- **An address kind that reaches a path which does not know it.** Item 2 of the design makes the compiler list
  those paths; the tests of step 2 cover the ones named in the scope.
- **Older peers and wallets** are not touched: no message of the network carries a Taproot address, and the
  node's own addresses do not change.
