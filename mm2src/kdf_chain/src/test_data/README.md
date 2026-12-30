# Header test fixtures

Hex-encoded header bytes exactly as an Electrum server returned them. The file name is
`<coin>_<first height>_x<count>_<note>.hex` (`lone` for a single header).

## PIVX and LBC fixtures (fetched 2026-10-26)

Fetched without a checkpoint height, with `blockchain.block.headers(start, 11)`, over the public
Electrum protocol (protocol 1.4), from the servers the coin registry lists: PIVX from
`electrum01.chainster.org:50001` (ElectrumX 1.19.0, tip 5642868), LBC from
`lbc.electrum1.cipig.net:10067` (ElectrumX 2.0.0, tip 2209636). Every window returned all 11
headers.

| File | Chain heights | Header versions | Served bytes |
|---|---|---|---|
| `pivx_100000_x11_v3.hex` | 100000..100010 | 3 | 11 x 80 |
| `pivx_863780_x11_v3_to_v4.hex` | 863780..863790 | 3 (7 headers), then 4 (4 headers) | 7 x 80 + 4 x 112 |
| `pivx_1500000_x11_v4.hex` | 1500000..1500010 | 4 | 11 x 112 |
| `pivx_1900000_x11_v5.hex` | 1900000..1900010 | 5 | 11 x 112 |
| `pivx_2153195_x11_v6_to_v7.hex` | 2153195..2153205 | 6 (5 headers), then 7 (6 headers) | 5 x 112 + 6 x 80 |
| `pivx_2400000_x11_v7.hex` | 2400000..2400010 | 7 | 11 x 80 |
| `pivx_2700495_x11_v7_to_v8.hex` | 2700495..2700505 | 7 (5 headers), then 8 (6 headers) | 5 x 80 + 6 x 112 |
| `pivx_3000000_x11_v10_v11.hex` | 3000000..3000010 | 10 and 11, interleaved | 11 x 112 |
| `pivx_5642858_x11_v11_tip.hex` | 5642858..5642868 | 11 | 11 x 112 |
| `lbc_1_x11.hex` | 1..11 | `0x20000000` | 11 x 112 |
| `lbc_500000_x11.hex` | 500000..500010 | `0x20000000` | 11 x 112 |
| `lbc_2000000_x11.hex` | 2000000..2000010 | `0x20000000` | 11 x 112 |
| `lbc_2209626_x11_tip.hex` | 2209626..2209636 | `0x20000000` | 11 x 112 |

The PIVX windows reproduce the version thresholds of CRD ch.37 section 37.5.2 / R37.5.5 on live
data: 80 bytes for versions 3 and below and for 7, 112 bytes for 4 to 6 and for 8 and above.

## Runebase (RUNES) fixtures (fetched 2026-10-26)

Same method, from `electrum2.runebase.io:50002` over TLS with certificate verification
(Runebase ElectrumX 1.16.0, tip 2953207). The coin is a `"QTUM"` family coin (CRD ch.37 R37.5.5),
so its headers are Qtum-shaped: the standard 80 bytes, the state and UTXO roots, the stake prevout and
a length-prefixed block signature.

| File | Chain heights | Served bytes |
|---|---|---|
| `runes_2953197_x11_qtum_tip.hex` | 2953197..2953207 | 11 x 246 (2706 bytes) |
| `runes_500000_x11_qtum.hex` | 500000..500010 | 11 x 251 (2761 bytes) |


## Kerrigan (KRGN) fixtures (fetched 2026-11-18 and 2026-11-22)

Real Kerrigan chain data, fetched on 2026-11-18 from a public Kerrigan Electrum server
(ElectrumX 1.19.0, protocol 1.4, tip 188838) with
`blockchain.block.headers(188818, 11)` and `blockchain.block.header(height)`. The four mining
algorithms use four layouts (CRD ch.37 R37.5.11); the algorithm is bits 8 to 11 of the version.

| File | Chain heights | Algorithm and size |
|---|---|---|
| `krgn_188818_mixed_sizes.hex` | 188818..188828 | 11 headers, 8492 bytes: Equihash(200,9) x4 (1487 each), Equihash(192,7) x4 (543 each), KawPoW x3 (124 each); sizes in order 1487, 1487, 543, 543, 543, 124, 124, 1487, 1487, 543, 124 |
| `krgn_191181_window11.hex` | 191181..191191 | 11 headers, 7085 bytes: X11 x1 (80), KawPoW x3 (124 each), Equihash(192,7) x4 (543 each), Equihash(200,9) x3 (1487 each); sizes in order 124, 124, 1487, 80, 543, 543, 543, 124, 543, 1487, 1487. All four sizes in one `blockchain.block.headers(191181, 11)` answer of a public Kerrigan Electrum server on 2026-11-22 |
| `krgn_188629_lone_x11.hex` | 188629 | X11, 80 bytes |
| `krgn_188823_lone_kawpow.hex` | 188823 | KawPoW, 124 bytes |
| `krgn_188818_lone_equihash_200_9.hex` | 188818 | Equihash(200,9), 1487 bytes |
| `krgn_188820_lone_equihash_192_7.hex` | 188820 | Equihash(192,7), 543 bytes |

## Dash-layout transaction fixtures (fetched 2026-11-22)

One transaction per file, raw bytes as hex, exactly as returned by `blockchain.transaction.get` from a public DASH
Electrum server (DASH rows) or a public Kerrigan Electrum server (Kerrigan row). Each hex hashes (double SHA-256,
reversed) to its txid. They back CRD ch.38 T38.6.10.1 to T38.6.10.4.

| File | Chain, height | txid | Version / type | Inputs / outputs | Payload |
|---|---|---|---|---|---|
| `dash_2576221_type5_cbtx.hex` | DASH 2576221 | `82efdfbb4adb79d9c590cd83c316acb8c40d51c975a519733ff2d420d469e7ed` | 3 / 5 | 1 / 3 | 175 bytes |
| `dash_2576104_type1_proregtx.hex` | DASH 2576104 | `8a334dff3c0c0d7616b809a837798a70294c5fbd0e36604191de75d2670caf4e` | 3 / 1 | 1 / 1 | 274 bytes |
| `dash_2576170_type9_assetunlock.hex` | DASH 2576170 | `0bfefcc1c944d1a0c885a1de834d7587c4069d944b6b28e9c2e16b80a07a3cc4` | 3 / 9 | 0 / 1 | 145 bytes |
| `dash_2576220_v3_type0.hex` | DASH 2576220 | `0d9754c759a993b6ca598a2c6dae7935ffaeeceb77498da1e280437946b5ec8b` | 3 / 0 | 19 / 2 | none |
| `krgn_191125_type10_sapling.hex` | Kerrigan 191125 | `6b99a0b216da1e96b2eacc0ed9db4993301342f45d21c3a3dfeafbfeadd2ad11` | 3 / 10 | 0 / 1 | 2356 bytes |
| `dash_2576219_type6_qc.hex` | DASH 2576219 | `c28c2cf4b6aa304430b0c5ef53763fcd8398451307843e54f5618f4da87f6d07` | 3 / 6 | 0 / 0 | 341 bytes |

## Flux proof-of-node fixtures (fetched 2026-12-17)

Real Flux chain data, fetched on 2026-12-17 from public Flux Electrum servers of the coin registry with
`blockchain.block.headers(start, 11)` and `blockchain.block.header(height)`. From height 2020000 the chain's
headers have version 100 and the proof-of-node layout (CRD ch.37 R37.5.12): no nonce and no solution, a
collateral outpoint and a length-prefixed block signature after the bits. Before that height they have the
Equihash layout of version 4.

| File | Chain heights | Header versions and sizes |
|---|---|---|
| `pon_3221263_x11_v100.hex` | 3221263..3221273 | 100; 11 headers, 2372 bytes, of 215 or 216 bytes each |
| `pon_2019995_x11_v4_to_v100.hex` | 2019995..2020005 | 4 (5 headers of 193 bytes), then 100 (6 headers of 215 or 216 bytes); 2257 bytes |
| `pon_2019999_lone_v4.hex` | 2019999 | 4, 193 bytes |
| `pon_2020000_lone_v100.hex` | 2020000 | 100, 215 bytes |

## Per-layout fixtures of the header survey (fetched 2026-12-17)

Public chain headers from the Electrum survey of 2026-12-17: for each coin of the coins file, the latest 11
headers (`blockchain.block.headers(tip - 10, 11)`, no checkpoint height), the tip
(`blockchain.headers.subscribe`) and single headers spread over the chain's history
(`blockchain.block.header(height)`), from the servers the coins file lists. In
`survey_2026-12-17/`, the first word of a file name is the file of `header/layouts/` the fixture is for,
then the coin, the first height and `x11` for a list or `lone` for a single header. The proof-of-node
list of the same survey is `pon_3221263_x11_v100.hex` above.

| File | Chain heights | Header versions and sizes |
|---|---|---|
| `bitcoin_btc_980566_x11.hex`, `bitcoin_btc_980576_lone.hex` | BTC 980566..980576 | 80 bytes each |
| `auxpow_doge_6502665_x11.hex`, `auxpow_doge_6502675_lone.hex` | DOGE 6502665..6502675 | `0x00620104`, merged-mined with the proof, 645 to 893 bytes; 9139 bytes |
| `equihash_kmd_5234056_x11.hex` | KMD 5234056..5234066 | 4, 1487 bytes each |
| `equihash_vrsc_4368849_lone.hex` | VRSC 4368849 | served `0x00010004` (Verus), 1487 bytes |
| `firo_firo_1431129_x11.hex` | FIRO 1431129..1431139 | `0x20001000`, ProgPoW, 120 bytes each |
| `firo_firo_408896_lone.hex` | FIRO 408896 | `0x20001000`, MTP, 180 bytes |
| `flux_flux_3221273_lone.hex` | FLUX 3221273 | 100, 215 bytes |
| `kawpow_rvn_4672784_x11.hex`, `kawpow_rvn_4672794_lone.hex` | RVN 4672784..4672794 | `0x30000000`, 120 bytes each |
| `kawpow_rvn_1168198_lone.hex` | RVN 1168198 | `0x30000000`, 80 bytes (before the chain's KawPoW switch) |
| `kerrigan_krgn_207291_x11.hex`, `kerrigan_krgn_207301_lone.hex` | KRGN 207291..207301 | Equihash(200,9), Equihash(192,7) and KawPoW interleaved: 1487, 543 and 124 bytes; 9436 bytes |
| `lbry_lbc_2247585_x11.hex`, `lbry_lbc_2247595_lone.hex` | LBC 2247585..2247595 | `0x20000000`, 112 bytes each |
| `pivx_pivx_5716904_x11.hex`, `pivx_pivx_5716914_lone.hex` | PIVX 5716904..5716914 | 11, 112 bytes each |
| `qtum_qtum_6400344_x11.hex`, `qtum_qtum_6400354_lone.hex` | QTUM 6400344..6400354 | `0x20000000`, 311 bytes (246 the last); 3356 bytes |
| `riecoin_ric_2689846_x11.hex`, `riecoin_ric_2689856_lone.hex` | RIC 2689846..2689856 | `0x20000000`, 112 bytes each |
| `kawpow_auxpow_mixed_mewc_2190139_x11.hex`, `kawpow_auxpow_mixed_mewc_2190149_lone.hex` | MEWC 2190139..2190149 | `0x30090000`, native, 120 bytes each |
| `kawpow_auxpow_mixed_mewc_1955490_lone.hex` | MEWC 1955490 | `0x30090100`, merged-mined, served as 80 bytes without the proof |
| `detect_nav_10970030_x11.hex`, `detect_nav_10970040_lone.hex` | NAV 10970030..10970040 | `0x7bf5ffff` (the merged-mining flag set), 80 bytes each |
| `detect_bch_912006_lone.hex` | BCH 912006 | `0x30000000`, 80 bytes |
| `kawpow_shc_88666_x11.hex` | SHC 88666..88676 | `0x20000000`, the 120-byte KawPoW form, 1320 bytes |
| `kawpow_shc_0_lone.hex` | SHC 0 (genesis) | 1, the 120-byte KawPoW form |
| `primecoin_xpm_7146503_x11.hex`, `primecoin_xpm_7146513_lone.hex` | XPM 7146503..7146513 | `0x20000000`, 88 to 90 bytes each (the length-prefixed multiplier); 978 bytes |
| `primecoin_xpm_510465_lone.hex` | XPM 510465 | 2, 92 bytes |

The SHC and XPM files were added on 2026-12-20 from the same survey data (the list and tip of each coin,
and single headers sampled along the chain), for the `kawpow` and `primecoin` layouts (CRD ch.37 R37.5.14).

## Bitcoin Atom fixture (fetched 2026-12-20)

Fetched on 2026-12-20 with `blockchain.block.headers(505883, 11)`, without a checkpoint height, over the
public Electrum protocol (protocol 1.4.2, TLS with certificate verification) from
`bca-main.swaps.org:54002` (ElectrumX 1.16.0, tip 1038295), a server of the coins file's `BCA` entry;
`electrumx.bitcoinatom.io:50002` returned the same bytes. The chain's headers gain a four-byte flags word
from height 505888 (CRD ch.37 R37.5.10, R37.5.14).

| File | Chain heights | Header versions and sizes |
|---|---|---|
| `bca_505883_x11_80_to_84.hex` | 505883..505893 | `0x20000000`; 5 headers of 80 bytes (505883..505887), then 6 of 84 bytes with the flags word `0x80000000`; 904 bytes |
