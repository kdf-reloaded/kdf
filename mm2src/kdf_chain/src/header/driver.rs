//! The one reader of served header bytes, for every layout (plan `docs/plans/utxo-header-layouts.md`,
//! *Design*). It passes each header its height, records the bytes each header was served as, requires
//! that the bytes are consumed exactly, and applies the retry as plain 80-byte headers of CRD ch.37
//! R37.5.6 for the layouts that have it. No layout repeats this.

use super::layout::{HeaderContext, HeaderLayout};
use super::layouts::bitcoin;
use super::{BlockHeader, HeaderFields};
use crate::raw_header::MIN_RAW_HEADER_SIZE;
use serialization::Reader;

/// One header as read, with the bytes it was served as.
pub(crate) type ServedHeader<'a> = (BlockHeader, &'a [u8]);

/// Reads one header from exactly the bytes served for it at `height`.
///
/// # Errors
///
/// The codec error of the layout's read when it does not consume `bytes` exactly and the retry of
/// R37.5.6 does not apply; the error of the retry when it applies and fails too.
pub fn read_header(layout: &dyn HeaderLayout, bytes: &[u8], height: u64) -> Result<BlockHeader, serialization::Error> {
    let mut read = read_served(layout, bytes, 1, height, false)?;
    // Exactly one header was read.
    read.pop()
        .map(|(header, _)| header)
        .ok_or(serialization::Error::UnexpectedEnd)
}

/// Reads `count` consecutive headers, the first at `start_height`, from the concatenated bytes a chain
/// backend served for them (for example the `hex` of an Electrum `blockchain.block.headers` response).
/// The list must end exactly at the end of `bytes`; a list that runs out early or leaves trailing bytes
/// is rejected whole, never truncated.
///
/// # Errors
///
/// As [`read_header`], for the list as a whole; also when a header's height does not fit `u64`.
pub fn read_header_list(
    layout: &dyn HeaderLayout,
    bytes: &[u8],
    count: usize,
    start_height: u64,
) -> Result<Vec<BlockHeader>, serialization::Error> {
    Ok(read_served(layout, bytes, count, start_height, true)?
        .into_iter()
        .map(|(header, _)| header)
        .collect())
}

/// Reads `count` headers with `layout` and, if that fails and the layout has the retry, as plain
/// 80-byte headers when `bytes` is exactly 80 bytes per header. Returns each header with its served
/// bytes.
pub(crate) fn read_served<'a>(
    layout: &dyn HeaderLayout,
    bytes: &'a [u8],
    count: usize,
    start_height: u64,
    in_list: bool,
) -> Result<Vec<ServedHeader<'a>>, serialization::Error> {
    match read_exactly(layout, bytes, count, start_height, in_list, |reader, ctx| {
        layout.read(reader, ctx)
    }) {
        Err(_) if layout.retries_as_plain() && count.checked_mul(MIN_RAW_HEADER_SIZE) == Some(bytes.len()) => {
            read_exactly(layout, bytes, count, start_height, in_list, |reader, _| {
                bitcoin::read(reader)
            })
        },
        read => read,
    }
}

/// Reads `count` headers with `read`, one after the other, and requires that they end exactly at the
/// end of `bytes`. Each header keeps the bytes it was read from and the identity `layout` names for them.
fn read_exactly<'a, F>(
    layout: &dyn HeaderLayout,
    bytes: &'a [u8],
    count: usize,
    start_height: u64,
    in_list: bool,
    mut read: F,
) -> Result<Vec<ServedHeader<'a>>, serialization::Error>
where
    F: FnMut(&mut Reader<&'a [u8]>, &HeaderContext) -> Result<HeaderFields, serialization::Error>,
{
    let mut reader = Reader::new(bytes);
    let mut headers = Vec::new();
    for position in 0..count {
        let height = u64::try_from(position)
            .ok()
            .and_then(|position| start_height.checked_add(position))
            .ok_or_else(|| {
                serialization::Error::Custom(format!(
                    "the height of header {position} of a list from {start_height} does not fit 64 bits"
                ))
            })?;
        let start = bytes.len() - reader.remaining_len();
        let fields = read(&mut reader, &HeaderContext { height, in_list })?;
        let end = bytes.len() - reader.remaining_len();
        let served = &bytes[start..end];
        headers.push((
            BlockHeader::from_served(fields, served, layout.identity(served)),
            served,
        ));
    }
    if reader.is_finished() {
        Ok(headers)
    } else {
        Err(serialization::Error::UnreadData)
    }
}
