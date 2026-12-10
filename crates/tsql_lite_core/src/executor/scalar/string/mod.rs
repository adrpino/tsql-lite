pub(crate) mod basic;
pub(crate) mod format;
pub(crate) mod matching;

pub(crate) const MAX_STRING_RESULT_BYTES: usize = 64 * 1024 * 1024;

pub(crate) use basic::*;
pub(crate) use format::*;
pub(crate) use matching::*;
