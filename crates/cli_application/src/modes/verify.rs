//! Implements the verify mode for the command-line application.
//!
//! This module contains the `run_verify` function, which decodes every
//! entry in an archive and checks it against the hashes the archive stores,
//! as extraction does, without writing anything.

use std::{
    fmt::Display,
    hash::Hash,
    io::{self, BufWriter},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use bitcode::Decode;
use serde::{Deserialize, Serialize};
use tracing::debug;

use sprite_shrink::{
    SSMC_UID, FileHeader, Hashable, HashType, IsCancelled, ParsedSSMC,
};
use sprite_shrink_cd::{SSMD_UID, ParsedSSMD, write_disc};

use super::extract::{
    EntryPlan, decode_ssmc_file, disc_size, ssmc_entry, ssmd_entry,
};
use crate::{
    archive_parser::{get_file_header, get_ssmc_prefix, get_ssmd_prefix},
    arg_handling::Args,
    error_handling::CliError,
    progress::{byte_bar, shows_progress},
    storage_io::ArchiveFile,
};

/// Checks every entry in an archive.
///
/// Each file in an SSMC archive is decoded and every chunk checked against
/// its stored hash. Each disc in an SSMD archive is rebuilt and every data
/// chunk, audio block and the whole disc checked against their stored
/// hashes. The decoded bytes are discarded.
///
/// # Arguments
///
/// * `file_path`: The archive to check.
/// * `args`: `threads` for the number of decoding threads (0 or unset uses
///   every core), `quiet`, and `progress`.
/// * `running`: Cleared to stop the check.
///
/// # Errors
///
/// Returns the archive parser's errors if the header or metadata can't be
/// read; `CliError::DataIntegrity` if an entry's size in the table of
/// contents and its manifest disagree; `CliError::VerificationFailed`
/// naming the first entry that fails its checks; or `CliError::Cancelled`.
pub fn run_verify(
    file_path: &Path,
    args: &Args,
    running: &AtomicBool,
) -> Result<(), CliError> {
    let header = get_file_header(file_path)?;

    /*The match has no catch-all arm, so a new hash type doesn't compile
    until it's handled here.*/
    let (entries, bytes) = match HashType::try_from(header.hash_type)? {
        HashType::Xxh3_64 => {
            dispatch_verify::<u64>(file_path, &header, args, running)?
        }
        HashType::Xxh3_128 => {
            dispatch_verify::<u128>(file_path, &header, args, running)?
        }
    };

    if !args.quiet {
        let noun = if entries == 1 { "entry" } else { "entries" };
        println!("Verified {entries} {noun}, {bytes} bytes: no errors found.");
    }
    Ok(())
}

/// Checks the archive as the format its header names. Returns the number
/// of entries checked and the bytes they decode to.
fn dispatch_verify<H>(
    file_path: &Path,
    header: &FileHeader,
    args: &Args,
    running: &AtomicBool,
) -> Result<(usize, u64), CliError>
where
    H: Hashable
        + Display
        + Eq
        + Hash
        + Ord
        + Serialize
        + for<'de> Deserialize<'de>
        + for<'de> Decode<'de>,
{
    match header.format_id {
        SSMC_UID => {
            let prefix = get_ssmc_prefix::<H>(file_path, header)?;
            verify_ssmc(file_path, &prefix, args, running)
        }
        SSMD_UID => {
            let prefix = get_ssmd_prefix::<H>(file_path, header)?;
            verify_ssmd(file_path, &prefix, args, running)
        }
        id => Err(CliError::InvalidFormatID(id)),
    }
}

/// Names `entry` in `error`, unless the check was cancelled.
fn failed_entry(entry: &str, error: CliError) -> CliError {
    if error.is_cancelled() {
        error
    } else {
        CliError::VerificationFailed(entry.to_string(), Box::new(error))
    }
}

/// Decodes every file in an SSMC archive. Returns the number of files and
/// their bytes.
fn verify_ssmc<H>(
    file_path: &Path,
    prefix: &ParsedSSMC<H>,
    args: &Args,
    running: &AtomicBool,
) -> Result<(usize, u64), CliError>
where
    H: Hashable + Display + Eq + Hash,
{
    let count = prefix.toc.len();
    let mut total = 0_u64;
    for index in 0..count {
        let (fmp, entry) = ssmc_entry(&prefix.manifests, &prefix.toc, index)?;
        let size = fmp.chunk_metadata.iter().fold(0_u64, |total, chunk| {
            total.saturating_add(chunk.length.into())
        });
        let plan = EntryPlan::new(
            index,
            vec![entry.filename.clone()],
            size,
            entry.uncompressed_size,
        )?;
        total = total.saturating_add(plan.size);
    }

    let archive = ArchiveFile::open(file_path)?;
    let worker_count = args.threads.unwrap_or(0);
    let bar = byte_bar(shows_progress(args), total, "Verifying files...");

    for index in 0..count {
        let (fmp, entry) = ssmc_entry(&prefix.manifests, &prefix.toc, index)?;
        decode_ssmc_file(
            &archive,
            prefix,
            fmp,
            worker_count,
            running,
            |data| {
                bar.inc(data.len() as u64);
                Ok(())
            },
        )
        .map_err(|e| failed_entry(&entry.filename, e))?;
        debug!("{} verified", entry.filename);
    }
    bar.finish_with_message("Verification complete.");

    Ok((count, total))
}

/// Rebuilds every disc in an SSMD archive. Returns the number of discs and
/// their bytes.
fn verify_ssmd<H>(
    file_path: &Path,
    prefix: &ParsedSSMD<H>,
    args: &Args,
    running: &AtomicBool,
) -> Result<(usize, u64), CliError>
where
    H: Hashable + Display + Eq + Hash,
{
    let count = prefix.toc.len();
    let mut total = 0_u64;
    for index in 0..count {
        let (dm, entry) =
            ssmd_entry(&prefix.disc_manifests, &prefix.toc, index)?;
        let plan = EntryPlan::new(
            index,
            vec![entry.filename.clone()],
            disc_size(dm),
            entry.uncompressed_size,
        )?;
        total = total.saturating_add(plan.size);
    }

    let archive = ArchiveFile::open(file_path)?;
    let read_stored = |location: sprite_shrink::ChunkLocation| {
        archive.read(location.offset, location.compressed_length as usize)
    };
    let bar = byte_bar(shows_progress(args), total, "Verifying discs...");

    for index in 0..count {
        let (dm, entry) =
            ssmd_entry(&prefix.disc_manifests, &prefix.toc, index)?;
        /*write_disc writes through a BufWriter. With no buffer, each write
        goes straight to the sink, which discards it.*/
        let mut sink = BufWriter::with_capacity(0, io::sink());
        write_disc(
            dm,
            &prefix.indices,
            &prefix.data_dictionary,
            read_stored,
            &prefix.exception_blob,
            &prefix.subheader_table,
            &mut sink,
            args.threads.unwrap_or(0),
            || !running.load(Ordering::SeqCst),
            |bytes| bar.inc(bytes),
        )
        .map_err(|e| failed_entry(&entry.filename, CliError::from(e)))?;
        debug!("{} verified", entry.filename);
    }
    bar.finish_with_message("Verification complete.");

    Ok((count, total))
}
