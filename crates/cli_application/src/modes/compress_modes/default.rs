//! Implements the default compression mode for the command-line
//! application.
//!
//! This module contains `default_compression`, which opens the input files
//! and runs the library's compression pipeline over them: chunking every
//! file, checking that each rebuilds from the unique chunks, and
//! compressing those chunks into the archive.

use std::{
    collections::HashSet,
    fmt::{Debug, Display},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use bitcode::Encode;
use serde::Serialize;
use sprite_shrink::{
    ChunkOptions, ChunkStorage, CompressOptions, DictionaryTraining, HashType,
    Hashable, InputFile, SpriteShrinkError, chunk_files,
};
use tracing::debug;

use crate::{
    arg_handling::Args,
    auto_tune::{Search, auto_tune_dict},
    error_handling::CliError,
    progress::{CompressionProgress, byte_bar, shows_progress},
    storage_io::{InputFiles, entry_name, warn_about_leftover_temps},
    utils::set_priority,
};

/// The window size without `--window` or auto-tune, in bytes.
const DEFAULT_WINDOW_SIZE: u64 = 2 * 1024;

/// The dictionary size without `--dictionary` or auto-tune, in bytes.
const DEFAULT_DICTIONARY_SIZE: u64 = 16 * 1024;

/// Compresses `file_paths` into the archive at `final_output_path`.
///
/// Each file is read once to chunk it. The unique chunks are kept in memory
/// when the input fits, as the free-memory check decides; otherwise, or
/// with `--low-memory`, only where each was found is kept, and chunks are
/// read again from the inputs when they're needed. Every file is then
/// rebuilt from the unique chunks and checked against its XXH3-128 hash before
/// the chunks are compressed. With `--auto-tune`, window and dictionary
/// sizes are tried first.
///
/// `--threads` limits chunking, checking and compression.
///
/// # Arguments
///
/// * `file_paths`: The files to archive.
/// * `final_output_path`: Where to write the archive.
/// * `args`: The user's settings.
/// * `hash_type`: The hash type `H` is, recorded in the archive header.
/// * `running`: Cleared to cancel the run.
///
/// # Errors
///
/// Returns an error if an input can't be opened or read, a file doesn't
/// rebuild from the unique chunks (a hash collision), an input changes
/// while it's being compressed, the run is cancelled, or the archive can't
/// be written.
pub fn default_compression<H>(
    file_paths: Vec<PathBuf>,
    final_output_path: &Path,
    args: &Args,
    hash_type: HashType,
    running: Arc<AtomicBool>,
) -> Result<(), CliError>
where
    H: Hashable
        + Debug
        + Display
        + Encode
        + Ord
        + Serialize
        + for<'de> serde::Deserialize<'de>,
{
    debug!("Running default compression mode.");

    //Before this run makes a temp file of its own.
    warn_about_leftover_temps([final_output_path]);

    set_priority()?;

    let (paths, inputs) = unique_inputs(file_paths)?;
    let input_data_size: u64 = inputs.iter().map(|input| input.size).sum();
    let storage = super::chunk_storage(args, input_data_size);

    /*Reads the inputs at an offset, so it can be called from several
    threads at once, keeping only a few open. Cloned for each auto-tune
    trial.*/
    let read = {
        let files = Arc::new(InputFiles::new(paths, InputFiles::OPEN_LIMIT));
        move |input: usize, offset: u64, buf: &mut [u8]| {
            files.read(input, offset, buf)
        }
    };
    let cancelled = move || !running.load(Ordering::SeqCst);

    let threads = args.threads.unwrap_or(0);
    let level = i32::from(args.compression_level);

    let mut window_size =
        args.window.map_or(DEFAULT_WINDOW_SIZE, |size| size.as_u64());
    let mut dictionary_size =
        args.dictionary.map_or(DEFAULT_DICTIONARY_SIZE, |size| size.as_u64());
    let training = DictionaryTraining::from(args.dictionary_training);

    let mut kept = None;
    if args.auto_tune && args.window.is_none() {
        let search = Search::default_window(DEFAULT_WINDOW_SIZE);
        (window_size, kept) =
            super::tune_window(args, search, storage, |window_size| {
                let options = ChunkOptions {
                    window_size,
                    worker_threads: threads,
                    storage: ChunkStorage::Source,
                };
                let trial = chunk_files::<H, _, _, _, _>(
                    inputs.clone(),
                    read.clone(),
                    cancelled.clone(),
                    options,
                    |_| {},
                )?;
                Ok((
                    trial.test_compression(level, dictionary_size, threads)?,
                    trial,
                ))
            })?;
    }

    let chunked = if let Some(trial) = kept {
        trial
    } else {
        let chunking_bar = byte_bar(
            shows_progress(args),
            input_data_size,
            "Chunking files...",
        );
        let chunked = chunk_files::<H, _, _, _, _>(
            inputs,
            read,
            cancelled,
            ChunkOptions { window_size, worker_threads: threads, storage },
            |bytes| chunking_bar.inc(bytes),
        )?;
        chunking_bar.finish_with_message("File chunking complete.");
        chunked
    };

    if args.auto_tune && args.dictionary.is_none() {
        dictionary_size = auto_tune_dict(
            args,
            Search::default_dictionary(DEFAULT_DICTIONARY_SIZE),
            |dictionary_size| {
                Ok(chunked.test_compression(level, dictionary_size, threads)?)
            },
        )?;
    }

    debug!("All files processed. Verifying data...");

    let verification_bar =
        byte_bar(shows_progress(args), input_data_size, "Verifying files...");
    chunked.verify(threads, |bytes| verification_bar.inc(bytes))?;
    verification_bar.finish_with_message("File verification passed!");
    debug!("File verification passed!");

    let mut writer = super::temp_writer(final_output_path)?;
    let compression_progress = CompressionProgress::new(args);
    let compressed = chunked.compress(
        CompressOptions {
            compression_level: level,
            dictionary_size,
            dictionary_training: training,
            worker_threads: threads,
            hash_type: hash_type.id(),
        },
        /*An I/O error, not CliError's, which shows only "I/O Error": the
        compressor passes a write error on as text, and this keeps the
        cause, such as a full disk.*/
        |chunk: &[u8]| writer.write_all(chunk).map_err(SpriteShrinkError::from),
        compression_progress.callback(),
    )?;
    compression_progress.finish();
    super::note_if_no_dictionary(dictionary_size, compressed.dictionary_size);

    super::finish_archive(
        final_output_path,
        args,
        writer,
        &compressed.prefix,
        input_data_size,
    )
}

/// The inputs among `file_paths`, each with its entry name and size, and
/// their paths in the same order. A file given twice, such as through its
/// folder and on its own, is kept once.
///
/// # Errors
///
/// Returns an error if a path has no file name or its size can't be read.
fn unique_inputs(
    file_paths: Vec<PathBuf>,
) -> Result<(Vec<PathBuf>, Vec<InputFile>), CliError> {
    let mut paths = Vec::with_capacity(file_paths.len());
    let mut inputs = Vec::with_capacity(file_paths.len());
    let mut names = HashSet::with_capacity(file_paths.len());
    for path in file_paths {
        let name = entry_name(&path).ok_or_else(|| {
            CliError::UnusableName(
                path.display().to_string(),
                "it has no file name".to_string(),
            )
        })?;
        /*The input check refuses two different files with one name, so a
        name seen again is the same file given twice.*/
        if !names.insert(name.clone()) {
            continue;
        }
        let size = fs::metadata(&path)?.len();
        inputs.push(InputFile { name, size });
        paths.push(path);
    }
    Ok((paths, inputs))
}
