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
//! Files are compressed into an archive through an `SsmcCompressor`
//! (`ssmc_compressor_new`), which reads them through a callback, splits
//! them into chunks (`ssmc_compressor_chunk`), can check that every file
//! rebuilds from them (`ssmc_compressor_verify`), and compresses them
//! (`ssmc_compressor_compress`). Like the archive handle, it hides the
//! hash width. Its option, progress and result types are shared with
//! `sprite_shrink_cd`'s disc compressor.
//!
//! Every function but the free functions returns an `SsStatus`. The status
//! enums are shared with `sprite_shrink_cd`, whose header includes this
//! one. Strings an archive owns stay valid until it's freed.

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

mod ffi_compress_types;
pub use ffi_compress_types::{
    SS_DICTIONARY_FAST, SS_DICTIONARY_FULL, SS_DICTIONARY_OPTIMIZE,
    SS_STORAGE_MEMORY, SS_STORAGE_SOURCE,
    SsArchiveWriteFn, SsChunkOptions, SsCompressOptions, SsCompressed,
    SsProgress, SsProgressFn, SsStage,
    decode_dictionary_training,
};

mod ssmc_compress_ffi;
pub use ssmc_compress_ffi::{
    SsmcCompressor, SsmcInput, SsmcInputReadFn,
    ssmc_compressor_chunk, ssmc_compressor_compress, ssmc_compressor_free,
    ssmc_compressor_new, ssmc_compressor_set_progress,
    ssmc_compressor_test_compression, ssmc_compressor_unique_size,
    ssmc_compressor_verify,
};

mod ssmc_write_ffi;
pub use ssmc_write_ffi::ssmc_file_write;

mod ffi_status;
pub use ffi_status::{SsCallbackStatus, SsStatus};
