// SegWit addresses per BIP-141, BIP-173 (Bech32) and BIP-350 (Bech32m).
//
// Witness version 0 (P2WPKH / P2WSH) is written and read with the Bech32
// checksum. Witness version 1 (Taproot, BIP-341) is read only with the
// Bech32m checksum and a 32-byte program, and written with Bech32m; it is
// a destination of a send only (CRD ch.38 R38.6.2a). Versions 2 to 16 are
// refused.

use crate::AddressHashEnum;
use std::fmt;
use std::str::FromStr;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    InvalidSegwitAddressFormat,
    Bech32(bech32::Error),
    EmptyBech32Payload,
    InvalidWitnessVersion(u8),
    UnsupportedWitnessVersion(u8),
    InvalidWitnessProgramLength(usize),
    InvalidSegwitV0ProgramLength(usize),
    /// A witness version 0 address written with the Bech32m checksum (BIP-350 asks for Bech32).
    WitnessV0WithBech32m,
    /// A witness version 1 address written with the Bech32 checksum (BIP-350 asks for Bech32m).
    WitnessV1WithBech32,
    /// A witness version 1 address whose program is not 32 bytes long.
    InvalidSegwitV1ProgramLength(usize),
    UncompressedPubkey,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidSegwitAddressFormat => f.write_str("Invalid segwit address format"),
            Error::Bech32(e) => write!(f, "bech32: {}", e),
            Error::EmptyBech32Payload => f.write_str("the bech32 payload was empty"),
            Error::InvalidWitnessVersion(v) => write!(f, "invalid witness script version: {}", v),
            Error::UnsupportedWitnessVersion(v) => write!(
                f,
                "unsupported witness version {} (only witness versions 0 and 1 are supported)",
                v
            ),
            Error::InvalidWitnessProgramLength(l) => {
                write!(
                    f,
                    "the witness program must be between 2 and 40 bytes in length: length={}",
                    l
                )
            },
            Error::InvalidSegwitV0ProgramLength(l) => {
                write!(
                    f,
                    "a v0 witness program must be either of length 20 or 32 bytes: length={}",
                    l
                )
            },
            Error::WitnessV0WithBech32m => {
                f.write_str("a witness version 0 address must use the Bech32 checksum, but Bech32m was found")
            },
            Error::WitnessV1WithBech32 => {
                f.write_str("a witness version 1 (Taproot) address must use the Bech32m checksum, but Bech32 was found")
            },
            Error::InvalidSegwitV1ProgramLength(l) => {
                write!(
                    f,
                    "a witness version 1 (Taproot) program must be 32 bytes long: length={}",
                    l
                )
            },
            Error::UncompressedPubkey => f.write_str("an uncompressed pubkey was used where it is not allowed"),
        }
    }
}

impl Error {
    /// True for the refusals that a well-formed Bech32 or Bech32m string meets on its witness version, its checksum
    /// variant or the length of a version 1 program (CRD ch.38 R38.6.2a item 2). The address parser of a coin hands
    /// these reasons to the caller; every other failure keeps its plain "Invalid address" answer.
    pub fn is_witness_version_refusal(&self) -> bool {
        match self {
            Error::InvalidWitnessVersion(_)
            | Error::UnsupportedWitnessVersion(_)
            | Error::WitnessV0WithBech32m
            | Error::WitnessV1WithBech32
            | Error::InvalidSegwitV1ProgramLength(_) => true,
            Error::InvalidSegwitAddressFormat
            | Error::Bech32(_)
            | Error::EmptyBech32Payload
            | Error::InvalidWitnessProgramLength(_)
            | Error::InvalidSegwitV0ProgramLength(_)
            | Error::UncompressedPubkey => false,
        }
    }
}

impl From<bech32::Error> for Error {
    fn from(e: bech32::Error) -> Self { Error::Bech32(e) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AddressType {
    P2wpkh,
    P2wsh,
    P2tr,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SegwitAddress {
    pub hrp: String,
    version: bech32::u5,
    pub program: Vec<u8>,
}

impl SegwitAddress {
    /// The address of `hash`. The witness version follows the kind of the hash: version 1 for a
    /// [`AddressHashEnum::WitnessV1Program`], version 0 for every other kind.
    pub fn new(hash: &AddressHashEnum, hrp: String) -> SegwitAddress {
        let version = match hash {
            AddressHashEnum::AddressHash(_) | AddressHashEnum::WitnessScriptHash(_) => 0,
            AddressHashEnum::WitnessV1Program(_) => 1,
        };
        SegwitAddress {
            hrp,
            version: bech32::u5::try_from_u8(version).expect("witness version 0 or 1 < 32"),
            program: hash.to_vec(),
        }
    }

    /// The witness version of the address, 0 or 1.
    pub fn witness_version(&self) -> u8 { self.version.to_u8() }

    pub fn address_type(&self) -> Option<AddressType> {
        match self.version.to_u8() {
            0 => match self.program.len() {
                20 => Some(AddressType::P2wpkh),
                32 => Some(AddressType::P2wsh),
                _ => None,
            },
            1 if self.program.len() == 32 => Some(AddressType::P2tr),
            _ => None,
        }
    }

    /// The checksum variant of the address (BIP-350): Bech32 for witness version 0, Bech32m for every other.
    fn variant(&self) -> bech32::Variant {
        if self.version.to_u8() == 0 {
            bech32::Variant::Bech32
        } else {
            bech32::Variant::Bech32m
        }
    }

    pub fn is_standard(&self) -> bool { self.address_type().is_some() }
}

/// Wraps a `fmt::Write` and forwards every char in uppercase. Used for
/// QR-code rendering where uppercase bech32 yields denser QR codes
/// (alphanumeric mode).
struct UpperWriter<W: fmt::Write>(W);

impl<W: fmt::Write> fmt::Write for UpperWriter<W> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            self.0.write_char(c.to_ascii_uppercase())?;
        }
        Ok(())
    }
}

impl fmt::Display for SegwitAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut upper;
        let writer: &mut dyn fmt::Write = if f.alternate() {
            upper = UpperWriter(f);
            &mut upper
        } else {
            f
        };
        let mut bw = bech32::Bech32Writer::new(&self.hrp, self.variant(), writer)?;
        bech32::WriteBase32::write_u5(&mut bw, self.version)?;
        bech32::ToBase32::write_base32(&self.program, &mut bw)
    }
}

impl FromStr for SegwitAddress {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let hrp_end = s.rfind('1').ok_or(Error::InvalidSegwitAddressFormat)?;
        let hrp = s[..hrp_end].to_string();

        let (_, payload, variant) = bech32::decode(s)?;
        if payload.is_empty() {
            return Err(Error::EmptyBech32Payload);
        }

        let (v_slice, rest) = payload.split_at(1);
        let version = v_slice[0];
        let program: Vec<u8> = bech32::FromBase32::from_base32(rest)?;

        // BIP-350: version 0 with Bech32, every other version with Bech32m. Version 1 (Taproot) is taken with a
        // 32-byte program only; versions 2 to 16 are refused, so that no address of an undefined version is paid.
        match version.to_u8() {
            0 => {
                if variant != bech32::Variant::Bech32 {
                    return Err(Error::WitnessV0WithBech32m);
                }
                if program.len() < 2 || program.len() > 40 {
                    return Err(Error::InvalidWitnessProgramLength(program.len()));
                }
                if program.len() != 20 && program.len() != 32 {
                    return Err(Error::InvalidSegwitV0ProgramLength(program.len()));
                }
            },
            1 => {
                if variant != bech32::Variant::Bech32m {
                    return Err(Error::WitnessV1WithBech32);
                }
                if program.len() != 32 {
                    return Err(Error::InvalidSegwitV1ProgramLength(program.len()));
                }
            },
            v @ 2..=16 => return Err(Error::UnsupportedWitnessVersion(v)),
            v => return Err(Error::InvalidWitnessVersion(v)),
        }

        Ok(SegwitAddress { hrp, version, program })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Public;
    use crypto::sha256;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn p2wpkh_bitcoin_mainnet() {
        // tx b3c8c2b6cfc335abbcb2c7823a8453f55d64b2b5125a9a61e8737230cdb8ce20
        let bytes = unhex("033bc8c83c52df5712229a2f72206d90192366c36428cb0c12b6af98324d97bfbc");
        let pk = Public::from_slice(&bytes).unwrap();
        let addr = SegwitAddress::new(&AddressHashEnum::AddressHash(pk.address_hash()), "bc".into());
        assert_eq!(addr.to_string(), "bc1qvzvkjn4q3nszqxrv3nraga2r822xjty3ykvkuw");
        assert_eq!(addr.address_type(), Some(AddressType::P2wpkh));
    }

    #[test]
    fn p2wsh_bitcoin_mainnet() {
        let script = unhex("210279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798ac");
        let addr = SegwitAddress::new(&AddressHashEnum::WitnessScriptHash(sha256(&script)), "bc".into());
        assert_eq!(
            addr.to_string(),
            "bc1qrp33g0q5c5txsp9arysrx4k6zdkfs4nce4xj0gdcccefvpysxf3qccfmv3"
        );
        assert_eq!(addr.address_type(), Some(AddressType::P2wsh));
    }

    /// The scriptPubKey of a decoded address, built by hand from BIP-141: the version opcode (`OP_0`, or
    /// `OP_1`..`OP_16` = 0x51..0x60), a push of the program length, the program.
    fn script_of(version: u8, program: &[u8]) -> String {
        let opcode = if version == 0 { 0 } else { 0x50 + version };
        let mut script = vec![opcode, program.len() as u8];
        script.extend_from_slice(program);
        script.iter().map(|b| format!("{:02x}", b)).collect()
    }

    /// The witness version and program of a string with a valid Bech32 or Bech32m checksum, read without any
    /// rule of this crate.
    fn raw_decode(s: &str) -> (u8, Vec<u8>) {
        let (_, payload, _) = bech32::decode(s).unwrap();
        let program: Vec<u8> = bech32::FromBase32::from_base32(&payload[1..]).unwrap();
        (payload[0].to_u8(), program)
    }

    /// CRD ch.38 R38.6.2a item 2 and the acceptance paragraph: the valid addresses of the BIP-350 list. Version 0
    /// with 20 or 32 bytes and version 1 with 32 bytes decode to the listed scriptPubKey; version 1 with 40 bytes
    /// and versions 2 and 16 are well formed but refused by name.
    #[test]
    fn bip350_valid_vectors() {
        let decoded = [
            (
                "BC1QW508D6QEJXTDG4Y5R3ZARVARY0C5XW7KV8F3T4",
                "0014751e76e8199196d454941c45d1b3a323f1433bd6",
            ),
            (
                "tb1qrp33g0q5c5txsp9arysrx4k6zdkfs4nce4xj0gdcccefvpysxf3q0sl5k7",
                "00201863143c14c5166804bd19203356da136c985678cd4d27a1b8c6329604903262",
            ),
            (
                "tb1qqqqqp399et2xygdj5xreqhjjvcmzhxw4aywxecjdzew6hylgvsesrxh6hy",
                "0020000000c4a5cad46221b2a187905e5266362b99d5e91c6ce24d165dab93e86433",
            ),
            (
                "tb1pqqqqp399et2xygdj5xreqhjjvcmzhxw4aywxecjdzew6hylgvsesf3hn0c",
                "5120000000c4a5cad46221b2a187905e5266362b99d5e91c6ce24d165dab93e86433",
            ),
            (
                "bc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqzk5jj0",
                "512079be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
            ),
        ];
        for (address, script) in decoded {
            let parsed = SegwitAddress::from_str(address).unwrap_or_else(|e| panic!("{address}: {e}"));
            assert_eq!(
                script_of(parsed.witness_version(), &parsed.program),
                script,
                "{address}"
            );
            assert!(parsed.is_standard(), "{address}");
            // Written back with the checksum of its version. The decoder keeps the prefix as it was written, so
            // only the lower-case vectors are compared.
            if address == address.to_lowercase() {
                assert_eq!(parsed.to_string(), address, "{address}");
            }
        }

        // Well formed, with the listed script, and refused by name.
        let refused = [
            (
                "bc1pw508d6qejxtdg4y5r3zarvary0c5xw7kw508d6qejxtdg4y5r3zarvary0c5xw7kt5nd6y",
                "5128751e76e8199196d454941c45d1b3a323f1433bd6751e76e8199196d454941c45d1b3a323f1433bd6",
                Error::InvalidSegwitV1ProgramLength(40),
            ),
            ("BC1SW50QGDZ25J", "6002751e", Error::UnsupportedWitnessVersion(16)),
            (
                "bc1zw508d6qejxtdg4y5r3zarvaryvaxxpcs",
                "5210751e76e8199196d454941c45d1b3a323",
                Error::UnsupportedWitnessVersion(2),
            ),
        ];
        for (address, script, error) in refused {
            let (version, program) = raw_decode(address);
            assert_eq!(script_of(version, &program), script, "{address}");
            let refusal = SegwitAddress::from_str(address).err().expect("refused");
            assert_eq!(refusal, error, "{address}");
            assert!(refusal.is_witness_version_refusal(), "{address}");
        }
    }

    /// CRD ch.38 R38.6.2a item 2: every invalid address of the BIP-350 list is refused. The one with an unknown
    /// human-readable part (`tc`) is well formed for this decoder, which takes any prefix; the coin refuses it by
    /// its `bech32_hrp` (item 5).
    #[test]
    fn bip350_invalid_vectors() {
        let invalid = [
            (
                "bc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqh2y7hd",
                Error::WitnessV1WithBech32,
            ),
            (
                "tb1z0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqglt7rf",
                Error::UnsupportedWitnessVersion(2),
            ),
            (
                "BC1S0XLXVLHEMJA6C4DQV22UAPCTQUPFHLXM9H8Z3K2E72Q4K9HCZ7VQ54WELL",
                Error::UnsupportedWitnessVersion(16),
            ),
            (
                "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kemeawh",
                Error::WitnessV0WithBech32m,
            ),
            (
                "tb1q0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vq24jc47",
                Error::WitnessV0WithBech32m,
            ),
            (
                "bc1p38j9r5y49hruaue7wxjce0updqjuyyx0kh56v8s25huc6995vvpql3jow4",
                Error::Bech32(bech32::Error::InvalidChar('o')),
            ),
            (
                "BC130XLXVLHEMJA6C4DQV22UAPCTQUPFHLXM9H8Z3K2E72Q4K9HCZ7VQ7ZWS8R",
                Error::InvalidWitnessVersion(17),
            ),
            ("bc1pw5dgrnzv", Error::InvalidSegwitV1ProgramLength(1)),
            (
                "bc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7v8n0nx0muaewav253zgeav",
                Error::InvalidSegwitV1ProgramLength(41),
            ),
            (
                "BC1QR508D6QEJXTDG4Y5R3ZARVARYV98GJ9P",
                Error::InvalidSegwitV0ProgramLength(16),
            ),
            (
                "tb1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vq47Zagq",
                Error::Bech32(bech32::Error::MixedCase),
            ),
            (
                "bc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7v07qwwzcrf",
                Error::Bech32(bech32::Error::InvalidPadding),
            ),
            (
                "tb1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vpggkg4j",
                Error::Bech32(bech32::Error::InvalidPadding),
            ),
            ("bc1gmk9yu", Error::EmptyBech32Payload),
        ];
        for (address, error) in invalid {
            assert_eq!(SegwitAddress::from_str(address).err(), Some(error), "{address}");
        }

        let other_prefix =
            SegwitAddress::from_str("tc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vq5zuyut").unwrap();
        assert_eq!(other_prefix.hrp, "tc");
    }

    /// CRD ch.38 R38.6.2a item 2: the reasons a caller is told are the ones of the rule; a malformed string keeps
    /// its old, unnamed refusal.
    #[test]
    fn only_the_witness_version_reasons_are_named() {
        assert!(Error::WitnessV0WithBech32m.is_witness_version_refusal());
        assert!(Error::WitnessV1WithBech32.is_witness_version_refusal());
        assert!(Error::InvalidSegwitV1ProgramLength(31).is_witness_version_refusal());
        assert!(Error::UnsupportedWitnessVersion(2).is_witness_version_refusal());
        assert!(Error::InvalidWitnessVersion(17).is_witness_version_refusal());
        assert!(!Error::Bech32(bech32::Error::InvalidChecksum).is_witness_version_refusal());
        assert!(!Error::EmptyBech32Payload.is_witness_version_refusal());
        assert!(!Error::InvalidWitnessProgramLength(41).is_witness_version_refusal());
        assert!(!Error::InvalidSegwitV0ProgramLength(16).is_witness_version_refusal());
    }

    /// CRD ch.38 R38.6.2a item 4: one program under the main, test and regtest prefixes decodes to version 1 and
    /// is written back with the Bech32m checksum; `new` of a version 1 program gives the same address.
    #[test]
    fn taproot_address_round_trips_under_three_prefixes() {
        let program = unhex("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798");
        let addresses = [
            ("bc", "bc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqzk5jj0"),
            ("tb", "tb1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vq47zagq"),
            (
                "bcrt",
                "bcrt1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqc8gma6",
            ),
        ];
        for (hrp, address) in addresses {
            let parsed = SegwitAddress::from_str(address).unwrap();
            assert_eq!(parsed.hrp, hrp);
            assert_eq!(parsed.witness_version(), 1);
            assert_eq!(parsed.program, program);
            assert_eq!(parsed.address_type(), Some(AddressType::P2tr));
            assert_eq!(parsed.to_string(), address);

            let mut hash = AddressHashEnum::WitnessV1Program(Default::default());
            hash.copy_from_slice(&program);
            assert_eq!(SegwitAddress::new(&hash, hrp.into()).to_string(), address);
        }
    }

    /// CRD ch.38 R38.6.2a item 3: a 32-byte version 0 script hash is still written as a version 0 Bech32 address,
    /// and the same 32 bytes as a version 1 program as a different, Bech32m one.
    #[test]
    fn the_kind_of_the_hash_decides_the_witness_version() {
        let bytes = unhex("1863143c14c5166804bd19203356da136c985678cd4d27a1b8c6329604903262");
        let mut v0 = AddressHashEnum::default_witness_script_hash();
        v0.copy_from_slice(&bytes);
        let mut v1 = AddressHashEnum::WitnessV1Program(Default::default());
        v1.copy_from_slice(&bytes);

        let v0_address = SegwitAddress::new(&v0, "tb".into());
        assert_eq!(v0_address.witness_version(), 0);
        assert_eq!(
            v0_address.to_string(),
            "tb1qrp33g0q5c5txsp9arysrx4k6zdkfs4nce4xj0gdcccefvpysxf3q0sl5k7"
        );
        let v1_address = SegwitAddress::new(&v1, "tb".into());
        assert_eq!(v1_address.witness_version(), 1);
        assert_eq!(v1_address.address_type(), Some(AddressType::P2tr));
        assert_ne!(v1_address.to_string(), v0_address.to_string());
        assert!(SegwitAddress::from_str(&v1_address.to_string()).unwrap() == v1_address);
    }
}
