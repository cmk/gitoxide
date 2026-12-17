use std::collections::TryReserveError;

///
pub mod entry;
///
pub mod header;

/// Check a deterministic in-pack walk in constant space. OFS deltas move
/// backwards, but a REF delta may move in either direction. Brent's cycle
/// detector keeps one offset for intervals of doubling length. Once the
/// interval spans a cycle, the walk revisits that offset before it changes.
#[derive(Default)]
struct DeltaChain {
    len: u32,
    checkpoint: Option<crate::data::Offset>,
}

impl DeltaChain {
    fn visit(&mut self, offset: crate::data::Offset, pack_entries: u32) -> Result<(), Error> {
        if self.checkpoint == Some(offset) || self.len >= pack_entries {
            return Err(crate::data::entry::decode::Error::Corrupt {
                message: "cyclic in-pack delta chain",
            }
            .into());
        }
        self.len += 1;
        if self.len.is_power_of_two() {
            self.checkpoint = Some(offset);
        }
        Ok(())
    }
}

/// Returned by [`File::decode_header()`][crate::data::File::decode_header()],
/// [`File::decode_entry()`][crate::data::File::decode_entry()] and
/// [`File::decompress_entry()`][crate::data::File::decompress_entry()]
#[derive(thiserror::Error, Debug)]
#[expect(missing_docs)]
pub enum Error {
    #[error("Failed to decompress pack entry")]
    ZlibInflate(#[from] gix_zlib::inflate::Error),
    #[error("A delta chain could not be followed as the ref base with id {0} could not be found")]
    DeltaBaseUnresolved(gix_hash::ObjectId),
    #[error(transparent)]
    EntryType(#[from] crate::data::entry::decode::Error),
    #[error("Entry too large to fit in memory")]
    OutOfMemory,
    #[error(transparent)]
    Delta(#[from] crate::data::delta::apply::Error),
}

impl From<TryReserveError> for Error {
    #[cold]
    fn from(_: TryReserveError) -> Self {
        Self::OutOfMemory
    }
}

#[cfg(test)]
mod tests {
    use super::DeltaChain;

    #[test]
    fn a_cycle_after_a_prefix_ends_well_before_the_pack_entry_limit() {
        let mut chain = DeltaChain::default();
        for offset in [10, 5, 30, 20, 25] {
            chain
                .visit(offset, u32::MAX)
                .expect("distinct offsets are valid in either order");
        }
        let mut repeated = [30, 20, 25].into_iter().cycle().take(12);
        assert!(
            repeated.any(|offset| chain.visit(offset, u32::MAX).is_err()),
            "the detector must find a multi-entry cycle without trusting the pack size"
        );
    }
}
