use super::blocks::MAX_DIR_ID;
use super::names::{EMPTY, Refusal};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct RowFlags(pub(crate) u8);

impl RowFlags {
    pub(crate) const DIR: u8 = 1;
    pub(crate) const RULE_HIDDEN: u8 = 2;
    pub(crate) const SYMLINK: u8 = 4;
    pub(crate) const MASK: u8 = Self::DIR | Self::RULE_HIDDEN | Self::SYMLINK;

    pub(crate) fn new(is_dir: bool, rule_hidden: bool, is_symlink: bool) -> Self {
        Self(
            u8::from(is_dir)
                | (u8::from(rule_hidden) * Self::RULE_HIDDEN)
                | (u8::from(is_symlink) * Self::SYMLINK),
        )
    }

    #[inline]
    pub(crate) fn is_dir(self) -> bool {
        self.0 & Self::DIR != 0
    }

    #[inline]
    pub(crate) fn rule_hidden(self) -> bool {
        self.0 & Self::RULE_HIDDEN != 0
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Row {
    pub(crate) name: u32,
    parent_flags: u32,
}

const _: () = assert!(std::mem::size_of::<Row>() == 8);

impl Row {
    const PARENT_MASK: u32 = (1 << 29) - 1;
    const ROOT_ENCODED: u32 = Self::PARENT_MASK;
    const FLAG_SHIFT: u32 = 29;

    #[inline]
    pub(crate) fn encode_parent(parent: u32) -> Result<u32, Refusal> {
        if parent == EMPTY {
            Ok(Self::ROOT_ENCODED)
        } else if parent <= MAX_DIR_ID {
            Ok(parent)
        } else {
            Err("capacity")
        }
    }

    #[inline]
    pub(crate) fn new_with_encoded_parent(name: u32, encoded_parent: u32, flags: RowFlags) -> Self {
        debug_assert!(encoded_parent <= Self::PARENT_MASK);
        debug_assert!(flags.0 <= RowFlags::MASK);
        Self {
            name,
            parent_flags: encoded_parent
                | (u32::from(flags.0 & RowFlags::MASK) << Self::FLAG_SHIFT),
        }
    }

    pub(crate) fn new(name: u32, parent: u32, flags: RowFlags) -> Result<Self, Refusal> {
        if flags.0 > RowFlags::MASK {
            return Err("capacity");
        }
        let encoded_parent = Self::encode_parent(parent)?;
        Ok(Self::new_with_encoded_parent(name, encoded_parent, flags))
    }

    #[inline]
    pub(crate) fn raw_parts(self) -> (u32, u32) {
        (self.name, self.parent_flags)
    }

    #[inline]
    pub(crate) fn from_raw_parts(name: u32, parent_flags: u32) -> Self {
        Self { name, parent_flags }
    }

    #[inline]
    pub(crate) fn parent(self) -> u32 {
        let raw = self.parent_flags & Self::PARENT_MASK;
        if raw == Self::ROOT_ENCODED {
            EMPTY
        } else {
            raw
        }
    }

    #[inline]
    pub(crate) fn flags(self) -> RowFlags {
        RowFlags((self.parent_flags >> Self::FLAG_SHIFT) as u8)
    }

    #[inline]
    pub(crate) fn set_flags(&mut self, flags: RowFlags) {
        debug_assert!(flags.0 <= RowFlags::MASK);
        self.parent_flags = (self.parent_flags & Self::PARENT_MASK)
            | (u32::from(flags.0 & RowFlags::MASK) << Self::FLAG_SHIFT);
    }
}
