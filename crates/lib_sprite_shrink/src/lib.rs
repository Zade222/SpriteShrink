//! Builds and reads Sprite Shrink's SSMC archives: files split into
//! content-defined chunks, stored once each and compressed with Zstandard
//! against a shared dictionary.
//!
//! The library does no file I/O. The application opens, reads and writes
//! files, and passes the library bytes and callbacks: the read callbacks
//! fetch chunk data, and the write callbacks take the output. Operating
//! systems differ in how files are opened, locked and read, and a host such
//! as an emulator may not read from files at all.
//!
//! Only `u64` and `u128` can be chunk hashes ([`Hashable`]). They and some
//! of the types stored in an archive implement `bitcode`'s `Encode` and
//! `Decode`. That is how the archive is written, not part of this library's
//! stable interface: a `bitcode` update can change it.

mod archive;
pub use archive::{
    ArchiveBuilder, ChunkDecompressor, compress_chunks_with, decompress_chunk,
    decompress_chunk_checked, decompress_chunks_with,
};

mod compress;
pub use compress::{
    ChunkOptions, ChunkStorage, ChunkedFiles, CompressOptions,
    CompressedArchive, InputFile, chunk_files,
};

pub mod ffi;

mod lib_error_handling;
pub use lib_error_handling::{IsCancelled, SpriteShrinkError};

mod lib_structs;
pub use lib_structs::{
    ALGORITHM_ZSTD, HASH_TYPE_XXH3_64, HASH_TYPE_XXH3_128, SSMC_UID,
    ChunkHashState, ChunkHasher, ChunkLocation, ChunkMap, CompressionResult,
    FileHeader, FileManifestParent, FileRegion, HashType, ParsedSSMC, Progress,
    SSAChunkMeta, SSMCFormatData, SSMCTocEntry, SeekMetadata,
};

mod parsing;
pub use parsing::{
    MAGIC_NUMBER, OLDEST_SUPPORTED_VERSION, SS_SEED, SUPPORTED_VERSION,
    CheckedManifest, check_entry_name, parse_file_header,
    parse_ssmc_format_data, parse_ssmc_prefix, parse_ssmc_toc,
};

mod processing;
pub use processing::{
    MAX_CHUNK_LEN, MAX_DICTIONARY_SIZE, MAX_WINDOW_SIZE, MIN_DICTIONARY_SIZE,
    MIN_WINDOW_SIZE, DictionaryTraining, Hashable, SizeEstimate, SizeEstimator,
};

mod serialization;
pub use serialization::{build_ssmc_prefix, chunk_layout_order};
