use crate::{core, packed};
use molecule::prelude::Reader;

/*
 * Blockchain
 */

const MAX_DEP_TYPE: u8 = 1;
// Union item IDs from `schemas/extensions.mol` (`SyncMessage::SendBlock = 3`,
// `RelayMessage::CompactBlock = 0`); verified against generated `item_id()` in tests.
pub(crate) const SYNC_SEND_BLOCK_ITEM_ID: molecule::Number = 3;
pub(crate) const RELAY_COMPACT_BLOCK_ITEM_ID: molecule::Number = 0;

fn peek_table_field_count(slice: &[u8]) -> Option<usize> {
    let min_header_size = molecule::NUMBER_SIZE * 2;
    if slice.len() < min_header_size {
        return None;
    }
    let offset_first = molecule::unpack_number(&slice[molecule::NUMBER_SIZE..]) as usize;
    if !offset_first.is_multiple_of(molecule::NUMBER_SIZE) || offset_first < min_header_size {
        return None;
    }
    Some(offset_first / molecule::NUMBER_SIZE - 1)
}

impl<'r> packed::ScriptReader<'r> {
    fn check_data(&self) -> bool {
        !self.has_extra_fields() && core::ScriptHashType::verify_value(self.hash_type().into())
    }
}

impl<'r> packed::ScriptOptReader<'r> {
    fn check_data(&self) -> bool {
        self.to_opt().map(|i| i.check_data()).unwrap_or(true)
    }
}

impl<'r> packed::CellOutputReader<'r> {
    fn check_data(&self) -> bool {
        !self.has_extra_fields() && self.lock().check_data() && self.type_().check_data()
    }
}

impl<'r> packed::CellOutputVecReader<'r> {
    fn check_data(&self) -> bool {
        self.iter().all(|i| i.check_data())
    }
}

impl<'r> packed::CellDepReader<'r> {
    fn check_data(&self) -> bool {
        MAX_DEP_TYPE >= self.dep_type().into()
    }
}

impl<'r> packed::CellDepVecReader<'r> {
    fn check_data(&self) -> bool {
        self.iter().all(|i| i.check_data())
    }
}

impl<'r> packed::RawTransactionReader<'r> {
    fn check_data(&self) -> bool {
        !self.has_extra_fields()
            && self.outputs().len() == self.outputs_data().len()
            && self.cell_deps().check_data()
            && self.outputs().check_data()
    }
}

impl<'r> packed::TransactionReader<'r> {
    pub(crate) fn check_data(&self) -> bool {
        !self.has_extra_fields() && self.raw().check_data()
    }
}

impl<'r> packed::TransactionVecReader<'r> {
    fn check_data(&self) -> bool {
        self.iter().all(|i| i.check_data())
    }
}

impl<'r> packed::UncleBlockReader<'r> {
    fn check_data(&self) -> bool {
        !self.has_extra_fields()
    }
}

impl<'r> packed::UncleBlockVecReader<'r> {
    fn check_data(&self) -> bool {
        self.iter().all(|i| i.check_data())
    }
}

impl<'r> packed::BlockReader<'r> {
    /// Strictly verifies that `slice` conforms to a known block version
    /// (`Block` V0 or `BlockV1`), rejecting extra fields on any nested table
    /// as well as unknown or malformed block-level extra fields.
    pub fn verify_known_version(slice: &[u8]) -> molecule::error::VerificationResult<()> {
        match peek_table_field_count(slice) {
            Some(packed::BlockV1Reader::FIELD_COUNT) => packed::BlockV1Reader::verify(slice, false),
            _ => Self::verify(slice, false),
        }
    }

    fn check_data(&self) -> bool {
        let extra_ok = match self.count_extra_fields() {
            0 => true,
            1 => {
                let extension = packed::BlockV1Reader::new_unchecked(self.as_slice()).extension();
                packed::BytesReader::verify(extension.as_slice(), false).is_ok()
            }
            _ => false,
        };
        extra_ok && self.transactions().check_data() && self.uncles().check_data()
    }
}

/*
 * Network
 */

impl<'r> packed::BlockTransactionsReader<'r> {
    /// Recursively checks whether the structure of the binary data is correct.
    pub fn check_data(&self) -> bool {
        !self.has_extra_fields() && self.transactions().check_data() && self.uncles().check_data()
    }
}

impl<'r> packed::BlockProposalReader<'r> {
    /// Recursively checks whether the structure of the binary data is correct.
    pub fn check_data(&self) -> bool {
        !self.has_extra_fields() && self.transactions().check_data()
    }
}

impl<'r> packed::RelayTransactionReader<'r> {
    fn check_data(&self) -> bool {
        !self.has_extra_fields() && self.transaction().check_data()
    }
}

impl<'r> packed::RelayTransactionVecReader<'r> {
    fn check_data(&self) -> bool {
        self.iter().all(|i| i.check_data())
    }
}

impl<'r> packed::RelayTransactionsReader<'r> {
    /// Recursively checks whether the structure of the binary data is correct.
    pub fn check_data(&self) -> bool {
        !self.has_extra_fields() && self.transactions().check_data()
    }
}

impl<'r> packed::IndexTransactionReader<'r> {
    fn check_data(&self) -> bool {
        !self.has_extra_fields() && self.transaction().check_data()
    }
}

impl<'r> packed::IndexTransactionVecReader<'r> {
    fn check_data(&self) -> bool {
        self.iter().all(|i| i.check_data())
    }
}

impl<'r> packed::SendBlockReader<'r> {
    /// Strictly verifies that `slice` is a canonical `SendBlock` wrapping a
    /// known block version (`Block` V0 or `BlockV1`), with no extra fields on
    /// `SendBlock` or any nested table.
    pub fn verify_known_version(slice: &[u8]) -> molecule::error::VerificationResult<()> {
        let header_size = molecule::NUMBER_SIZE * 2;
        if slice.len() >= header_size
            && molecule::unpack_number(slice) as usize == slice.len()
            && molecule::unpack_number(&slice[molecule::NUMBER_SIZE..]) as usize == header_size
        {
            packed::BlockReader::verify_known_version(&slice[header_size..])
        } else {
            Self::verify(slice, false)
        }
    }

    /// Recursively checks whether the structure of the binary data is correct.
    pub fn check_data(&self) -> bool {
        !self.has_extra_fields() && self.block().check_data()
    }
}

impl<'r> packed::CompactBlockReader<'r> {
    /// Strictly verifies that `slice` conforms to a known compact block version
    /// (`CompactBlock` V0 or `CompactBlockV1`), rejecting extra fields on any
    /// nested table as well as unknown or malformed block-level extra fields.
    pub fn verify_known_version(slice: &[u8]) -> molecule::error::VerificationResult<()> {
        match peek_table_field_count(slice) {
            Some(packed::CompactBlockV1Reader::FIELD_COUNT) => {
                packed::CompactBlockV1Reader::verify(slice, false)
            }
            _ => Self::verify(slice, false),
        }
    }

    /// Recursively checks whether the structure of the binary data is correct.
    pub fn check_data(&self) -> bool {
        let extra_ok = match self.count_extra_fields() {
            0 => true,
            1 => {
                let extension =
                    packed::CompactBlockV1Reader::new_unchecked(self.as_slice()).extension();
                packed::BytesReader::verify(extension.as_slice(), false).is_ok()
            }
            _ => false,
        };
        extra_ok && self.prefilled_transactions().check_data()
    }
}

impl<'r> packed::SyncMessageReader<'r> {
    /// Strictly decodes a `SyncMessage` from wire bytes, permitting only known
    /// `Block` versions (`Block` V0 or `BlockV1`) inside `SendBlock`.
    pub fn from_wire_slice(slice: &'r [u8]) -> molecule::error::VerificationResult<Self> {
        if slice.len() >= molecule::NUMBER_SIZE
            && molecule::unpack_number(slice) == SYNC_SEND_BLOCK_ITEM_ID
        {
            packed::SendBlockReader::verify_known_version(&slice[molecule::NUMBER_SIZE..])?;
            Ok(Self::new_unchecked(slice))
        } else {
            Self::from_slice(slice)
        }
    }
}

impl<'r> packed::RelayMessageReader<'r> {
    /// Strictly decodes a `RelayMessage` from wire bytes, permitting only known
    /// `CompactBlock` versions (`CompactBlock` V0 or `CompactBlockV1`).
    pub fn from_wire_slice(slice: &'r [u8]) -> molecule::error::VerificationResult<Self> {
        if slice.len() >= molecule::NUMBER_SIZE
            && molecule::unpack_number(slice) == RELAY_COMPACT_BLOCK_ITEM_ID
        {
            packed::CompactBlockReader::verify_known_version(&slice[molecule::NUMBER_SIZE..])?;
            Ok(Self::new_unchecked(slice))
        } else {
            Self::from_slice(slice)
        }
    }
}
