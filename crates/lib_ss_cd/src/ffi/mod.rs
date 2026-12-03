//! The C interface: open an SSMD archive, read what discs it holds, write
//! a disc back through a callback, as one file or as its original files,
//! or read a disc's sectors in any order. Compression isn't available from
//! C yet.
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

mod archive;
pub use archive::*;

mod reader;
pub use reader::{
    SsmdDiscReader, ssmd_disc_reader_free, ssmd_disc_reader_open,
    ssmd_disc_reader_read,
};

mod status;
pub use sprite_shrink::ffi::{SsCallbackStatus, SsStatus};

mod write;
pub use write::{SsmdWriteFn, ssmd_disc_write};
