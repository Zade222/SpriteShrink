//! The C interface.
//!
//! An SSMC archive is opened from memory (`ssmc_archive_open_memory`, meant
//! for a mapped file) or through a read callback
//! (`ssmc_archive_open_reader`), and is an opaque `SsmcArchive` handle from
//! then on. The handle hides the archive's hash width, so one set of
//! functions reads every archive. Its files can be listed, written out
//! whole through a callback (`ssmc_file_write`), or read in any part
//! through a file reader (`ssmc_file_reader_open`), which borrows its
//! archive: the archive must be freed after every reader of it.
//!
//! Compressing is done with the archive builder and the processing and
//! serialization functions, which still come in `_u64` and `_u128` pairs.
//!
//! Every function but the free functions returns an `SsStatus`. The status
//! enums are shared with `sprite_shrink_cd`, whose header includes this
//! one. Strings an archive owns stay valid until it's freed.

pub mod archive_ffi;
pub use archive_ffi::*;

mod ffi_ownership;

pub mod ffi_types;
pub use ffi_types::*;

pub mod processing_ffi;
pub use processing_ffi::*;

pub mod serialization_ffi;
pub use serialization_ffi::*;

mod ssmc_archive_ffi;
pub use ssmc_archive_ffi::{
    SsmcArchive, SsmcReadFn, ssmc_archive_file_count, ssmc_archive_free,
    ssmc_archive_open_memory, ssmc_archive_open_reader, ssmc_file_name,
    ssmc_file_size,
};

mod ssmc_reader_ffi;
pub use ssmc_reader_ffi::{
    SsmcFileReader, ssmc_file_reader_free, ssmc_file_reader_open,
    ssmc_file_reader_read,
};

mod ssmc_write_ffi;
pub use ssmc_write_ffi::{SsmcWriteFn, ssmc_file_write};

mod ffi_status;
pub use ffi_status::{SsCallbackStatus, SsStatus};
