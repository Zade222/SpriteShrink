//! The types both compressors share: `SsmcCompressor` here and
//! `SsmdCompressor` in `sprite_shrink_cd`, whose header includes this one.

use std::ffi::c_void;

use crate::{ffi::ffi_status::SsStatus, processing::DictionaryTraining};

/// `SsChunkOptions::storage`: keep every unique chunk in memory until
/// it's compressed. The fastest, but needs memory for all of them.
pub const SS_STORAGE_MEMORY: u8 = 0;

/// `SsChunkOptions::storage`: keep only where each unique chunk was
/// first found, a few dozen bytes per chunk, and read it again through the
/// input read callback when it's needed, checking its hash. Every input
/// must stay readable and unchanged until compressing finishes.
pub const SS_STORAGE_SOURCE: u8 = 1;

/// `SsCompressOptions::dictionary_training`: zstd's default trainer on a
/// sample of the unique data spread over all of it, 128 bytes per
/// dictionary byte and at least 16 MiB. Fast, and the sample's memory
/// stays small whatever the input's size.
pub const SS_DICTIONARY_FAST: u8 = 0;

/// `SsCompressOptions::dictionary_training`: zstd's slower optimizing
/// trainer on the same sample as `SS_DICTIONARY_FAST`. Gives the smallest
/// archives, and needs several times the sample's size in memory.
pub const SS_DICTIONARY_OPTIMIZE: u8 = 1;

/// `SsCompressOptions::dictionary_training`: zstd's default trainer on
/// every unique chunk, up to 4 GiB. Holds a copy of the unique data while
/// training; with a dictionary of 128 KiB or more it can be slightly
/// smaller than `SS_DICTIONARY_FAST`.
pub const SS_DICTIONARY_FULL: u8 = 2;

/// The training level an `SS_DICTIONARY_*` value names, for both
/// compressors' C layers. A Rust function, not part of the C interface.
///
/// # Errors
///
/// `SsStatus::InvalidArgument` for any other value.
pub fn decode_dictionary_training(
    value: u8,
) -> Result<DictionaryTraining, SsStatus> {
    match value {
        SS_DICTIONARY_FAST => Ok(DictionaryTraining::Fast),
        SS_DICTIONARY_OPTIMIZE => Ok(DictionaryTraining::Optimize),
        SS_DICTIONARY_FULL => Ok(DictionaryTraining::Full),
        _ => Err(SsStatus::InvalidArgument),
    }
}

/// Settings for chunking (`ssmc_compressor_chunk`,
/// `ssmd_compressor_chunk`).
///
/// * `hash_type`: `HASH_TYPE_XXH3_64` or `HASH_TYPE_XXH3_128`, the hash the
///   chunks are found and stored by.
/// * `storage`: `SS_STORAGE_MEMORY` or `SS_STORAGE_SOURCE`.
/// * `window_size`: The average chunk size in bytes, from
///   `MIN_WINDOW_SIZE` to `MAX_WINDOW_SIZE`.
/// * `worker_count`: The most files or discs chunked at once, 0 for one
///   per core.
//
// `hash_type` and `storage` are integers, not enums: C lets any value be
// stored in an enum, and a Rust enum holding a value it doesn't list is
// undefined behaviour.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SsChunkOptions {
    pub hash_type: u8,
    pub storage: u8,
    pub window_size: u64,
    pub worker_count: usize,
}

/// Settings for compressing (`ssmc_compressor_compress`,
/// `ssmd_compressor_compress`).
///
/// * `compression_level`: The Zstandard level, 1 to 22.
/// * `dictionary_size`: The largest dictionary to train, in bytes, at most
///   `MAX_DICTIONARY_SIZE`. Under `MIN_DICTIONARY_SIZE`, 0 included, the
///   archive is built without a dictionary.
/// * `dictionary_training`: `SS_DICTIONARY_FAST`, `SS_DICTIONARY_OPTIMIZE`
///   or `SS_DICTIONARY_FULL`.
/// * `worker_count`: Threads compressing, 0 for one per core.
//
// `dictionary_training` is an integer for the same reason as
// `SsChunkOptions::storage`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SsCompressOptions {
    pub compression_level: i32,
    pub dictionary_size: u64,
    pub dictionary_training: u8,
    pub worker_count: usize,
}

/// What a compressor is doing when it reports progress. Each stage says
/// which compressor reports it.
///
/// cbindgen:rename-all=QualifiedScreamingSnakeCase
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SsStage {
    /// SSMD only: reading each disc to hash it and sort its sectors, before
    /// `SS_STAGE_CHUNKING`. `done` and `total` are bytes. Only the first
    /// `ssmd_compressor_chunk` reports it: later ones reuse its work.
    Classifying = 0,
    /// Splitting the inputs into chunks (SSMD: and the audio into blocks).
    /// `done` and `total` are bytes.
    Chunking = 1,
    /// Rebuilding each file or disc from the chunks to check it. `done`
    /// and `total` are bytes.
    Verifying = 2,
    /// SSMD only: compressing the audio blocks with FLAC. `done` and
    /// `total` are blocks. Not reported for discs without audio.
    CompressingAudio = 3,
    /// Training the dictionary. `done` and `total` are 0.
    TrainingDictionary = 4,
    /// Compressing the chunks. `done` and `total` are chunks.
    Compressing = 5,
    /// Building the archive's metadata. `done` and `total` are 0.
    Finalizing = 6,
}

/// A progress report: the stage, and how far through it the compressor
/// is. `done` only goes up within a stage.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SsProgress {
    pub stage: SsStage,
    pub done: u64,
    pub total: u64,
}

/// Takes a progress report. `progress` is valid only for the call.
///
/// It returns `SS_CALLBACK_STATUS_OK` to go on, or another value to stop
/// the operation: `SS_CALLBACK_STATUS_CANCELLED` to cancel it, anything
/// else for an error. The library stops at its next check, between
/// chunks, and makes no more reports for that call.
///
/// Reports come from several threads, but never two at once, so it needn't
/// be thread-safe, only callable from any thread. Work is held up while it
/// runs, and `SS_STAGE_COMPRESSING` and `SS_STAGE_COMPRESSING_AUDIO` report
/// once per chunk or block, so it should return quickly: a host that
/// redraws or logs should do so only every so often.
//
// `Option` so a null pointer from C is a `None` to check, not undefined
// behaviour; cbindgen writes it as a plain function pointer. It spells the
// signature out, as cbindgen doesn't follow an alias inside `Option`.
pub type SsProgressFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        progress: *const SsProgress,
    ) -> i32,
>;

/// What compressing gives back.
///
/// * `prefix`, `prefix_len`: Every byte of the archive before the
///   compressed data. The archive is the prefix followed by everything the
///   write callback was given, in order. The bytes belong to the
///   compressor and stay valid until it's freed.
/// * `dictionary_size`: The trained dictionary's size in bytes, 0 when the
///   size asked for was under `MIN_DICTIONARY_SIZE` or the input had too
///   little distinct data to train one.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SsCompressed {
    pub prefix: *const u8,
    pub prefix_len: usize,
    pub dictionary_size: u64,
}

/// Takes the next `length` bytes of the output, in order from its start:
/// the file `ssmc_file_write` is extracting, or the compressed data
/// `ssmc_compressor_compress` or `ssmd_compressor_compress` makes. `data`
/// is never null. An empty file gets no calls.
///
/// It returns `SS_CALLBACK_STATUS_OK` to go on, or another value to stop
/// the call: `SS_CALLBACK_STATUS_CANCELLED` to cancel it, anything else
/// for an error. It's called on the thread that called the function it was
/// given to.
//
// See `SsProgressFn` for why this is an `Option`.
pub type SsArchiveWriteFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        data: *const u8,
        length: usize,
    ) -> i32,
>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_dictionary_constant_names_its_level() {
        assert_eq!(
            decode_dictionary_training(SS_DICTIONARY_FAST),
            Ok(DictionaryTraining::Fast)
        );
        assert_eq!(
            decode_dictionary_training(SS_DICTIONARY_OPTIMIZE),
            Ok(DictionaryTraining::Optimize)
        );
        assert_eq!(
            decode_dictionary_training(SS_DICTIONARY_FULL),
            Ok(DictionaryTraining::Full)
        );
        assert_eq!(
            decode_dictionary_training(3),
            Err(SsStatus::InvalidArgument)
        );
    }
}
