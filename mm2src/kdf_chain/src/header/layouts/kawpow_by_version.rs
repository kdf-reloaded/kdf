//! The KawPoW layout by version (`chain_variant` `"RVN"`; CRD ch.37 R37.5.5, R37.5.14): a header whose
//! version value is exactly `0x30000000` is read in the 120-byte KawPoW form, any other header as std-80.
//! A header of that version served as 80 bytes (Ravencoin before its KawPoW switch) is read by the retry
//! as plain 80-byte headers (R37.5.6). A chain that carries the KawPoW form with other version values
//! needs the `kawpow` layout.

use super::{bitcoin, kawpow};
use crate::header::layout::{HeaderContext, HeaderIdentity, HeaderLayout};
use crate::header::HeaderFields;
use serialization::Reader;

/// The KawPoW layout by version.
#[derive(Debug)]
pub(crate) struct KawpowByVersion;

impl HeaderLayout for KawpowByVersion {
    fn names(&self) -> &'static [&'static str] { &["RVN"] }

    fn read(&self, reader: &mut Reader<&[u8]>, _ctx: &HeaderContext) -> Result<HeaderFields, serialization::Error> {
        let version = reader.read()?;
        if version == kawpow::KAWPOW_VERSION {
            kawpow::read_after_version(reader, version)
        } else {
            bitcoin::read_after_version(reader, version)
        }
    }

    fn identity(&self, _served: &[u8]) -> HeaderIdentity { HeaderIdentity::WholeHeader }

    fn retries_as_plain(&self) -> bool { true }
}
