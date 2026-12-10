use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::AtomicBool};

use sprite_shrink::{ChunkStorage, HashType, MIN_DICTIONARY_SIZE};
use tracing::info;

use crate::arg_handling::Args;
use crate::auto_tune::{Search, auto_tune_win};
use crate::error_handling::CliError;

use default::default_compression;
use optical::compress_optical_mode;

mod default;
mod optical;

/// Tunes the window size for `--auto-tune`. `trial` chunks the input with
/// a window size, into source storage so two trials never hold two copies
/// of the input, and returns the estimated archive size and the chunks.
///
/// Returns the window size and, in source `storage`, the trial chunked
/// with it, if it was measured: it's what chunking again would give, so
/// the caller uses it instead. In memory storage the trials aren't kept,
/// as the final chunking keeps the chunks themselves.
///
/// # Errors
///
/// Returns the first error from `trial`.
fn tune_window<T>(
    args: &Args,
    search: Search,
    storage: ChunkStorage,
    mut trial: impl FnMut(u64) -> Result<(u64, T), CliError>,
) -> Result<(u64, Option<T>), CliError> {
    let mut kept: Option<(u64, u64, T)> = None;
    let window_size = auto_tune_win(args, search, |window_size| {
        let (estimate, chunked) = trial(window_size)?;
        if storage == ChunkStorage::Source
            && kept.as_ref().is_none_or(|&(_, best, _)| estimate < best)
        {
            kept = Some((window_size, estimate, chunked));
        }
        Ok(estimate)
    })?;
    let kept = kept.and_then(|(window, _, chunked)| (window == window_size).then_some(chunked));
    Ok((window_size, kept))
}

/// Tells the user when the archive was built without a compression
/// dictionary: `trained_size` is 0. The library skips the dictionary when
/// `requested_size` is under [`MIN_DICTIONARY_SIZE`], or when it can't
/// train one because the input has too little distinct data, such as a
/// single small ROM.
fn note_if_no_dictionary(requested_size: u64, trained_size: u64) {
    if trained_size != 0 {
        return;
    }
    if requested_size < MIN_DICTIONARY_SIZE {
        info!(
            "Note: the archive was built without a compression dictionary, \
            since the dictionary size is under {MIN_DICTIONARY_SIZE} B."
        );
    } else {
        info!(
            "Note: the input has too little distinct data to train a \
            compression dictionary, so the archive was built without one."
        );
    }
}


pub fn run_default_compression(
    file_paths: Vec<PathBuf>,
    archive_path: &Path,
    args: &Args,
    hash_bit_length: &u32,
    running: Arc<AtomicBool>,
) -> Result<(), CliError> {
    match hash_bit_length {
        64 => default_compression::<u64>(
            file_paths,
            archive_path,
            args,
            HashType::Xxh3_64,
            running
        ),
        128 => default_compression::<u128>(
            file_paths,
            archive_path,
            args,
            HashType::Xxh3_128,
            running
        ),
        _ => Err(CliError::InvalidHashBitLength(
            "Must be 64 or 128.".to_string(),
        )),
    }
}


pub fn run_optical_compression(
    file_paths: Vec<PathBuf>,
    archive_path: &Path,
    args: &Args,
    hash_bit_length: &u32,
    running: Arc<AtomicBool>,
) -> Result<(), CliError> {
    match hash_bit_length {
        64 => compress_optical_mode::<u64>(
            file_paths,
            archive_path,
            args,
            HashType::Xxh3_64,
            running
        ),
        128 => compress_optical_mode::<u128>(
            file_paths,
            archive_path,
            args,
            HashType::Xxh3_128,
            running
        ),
        _ => Err(CliError::InvalidHashBitLength(
            "Must be 64 or 128.".to_string(),
        )),
    }
}
