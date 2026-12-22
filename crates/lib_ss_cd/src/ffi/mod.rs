//! The C interface: open an SSMD archive, read what discs it holds, write
//! a disc back through a callback, as one file, as its original files or
//! as one file per track (`SsmdLayout`), or read a disc's sectors in any
//! order; and compress discs into an archive.
//!
//! An archive is opened from memory (`ssmd_archive_open_memory`, meant for
//! a mapped file) or through a read callback
//! (`ssmd_archive_open_reader`), and is an opaque `SsmdArchive` handle
//! from then on. The handle hides the archive's hash width, so one set of
//! functions reads every archive.
//!
//! Every function but the free functions returns an `SsStatus`. Strings
//! the archive owns stay valid until it's freed; a CUE sheet is the
//! caller's, freed with `ssmd_string_free`.
//!
//! A disc reader (`ssmd_disc_reader_open`) borrows its archive, which must
//! be freed after every reader of it.
//!
//! Discs are compressed through an `SsmdCompressor`
//! (`ssmd_compressor_new`), given each disc's name and CUE sheet, a
//! callback that gives each file's size and one that reads the files. It
//! reads and splits the discs (`ssmd_compressor_chunk`), can check that
//! every disc rebuilds (`ssmd_compressor_verify`), and compresses them
//! (`ssmd_compressor_compress`). Its option, progress and result types
//! are `sprite_shrink`'s, shared with its file compressor.

mod archive;
pub use archive::*;

mod compress;
pub use compress::{
    SsmdCompressor, SsmdDiscInput, SsmdDiscReadFn, SsmdFileSizeFn,
    ssmd_compressor_chunk, ssmd_compressor_compress, ssmd_compressor_free,
    ssmd_compressor_new, ssmd_compressor_set_progress,
    ssmd_compressor_test_compression, ssmd_compressor_unique_size,
    ssmd_compressor_verify,
};

mod reader;
pub use reader::{
    SsmdDiscReader, ssmd_disc_reader_free, ssmd_disc_reader_open,
    ssmd_disc_reader_read,
};

mod status;
pub use sprite_shrink::ffi::{SsCallbackStatus, SsStatus};

mod write;
pub use write::{SsmdWriteFn, ssmd_disc_write};
