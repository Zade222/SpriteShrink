//! Implements the extraction mode for the command-line application.
//!
//! This module contains the `run_extraction` function, which is the main
//! entry point for the file extraction process. It handles reading an
//! archive's metadata, including the header, manifest, and chunk index,
//! then proceeds to decompress and write the files requested by the user
//! to the designated output directory.

use std::{
    cell::Cell,
    collections::HashMap,
    fmt::Display,
    fs::{create_dir_all, symlink_metadata},
    hash::Hash,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, atomic::{AtomicBool, Ordering},
    },
};
use bitcode::Decode;
use serde::{Deserialize, Serialize};
use tracing::{
    debug, info
};

use sprite_shrink::{
    SSMC_UID,
    HashType,
    CheckedManifest, ChunkLocation, FileHeader, FileManifestParent, Hashable,
    ParsedSSMC, IsCancelled, SSAChunkMeta, SSMCTocEntry, SpriteShrinkError,
    check_entry_name, decompress_chunks_with
};

use sprite_shrink_cd::{
    SSMD_UID,
    DiscManifest, ParsedSSMD, SSMDTocEntry,
    generate_cue_string, generate_split_cue_string, write_disc
};

use crate::{
    archive_parser::{get_file_header, get_ssmc_prefix, get_ssmd_prefix},
    arg_handling::Args,
    error_handling::CliError,
    progress::{byte_bar, shows_progress},
    storage_io::{
        ArchiveFile, ExistingFile,
        check_free_space, has_extension, warn_about_leftover_temps,
        write_split_via_temp,
        write_via_temp
    },
};

/// Write buffer for a file from an SSMC archive: 8 KiB, the size
/// `BufWriter::new` uses.
const FILE_WRITE_BUFFER_SIZE: usize = 8 * 1024;

/// Write buffer for a disc image: 2048 raw sectors of 2352 bytes (about
/// 4.6 MiB), so a disc is written in a few large writes.
const DISC_WRITE_BUFFER_SIZE: usize = 2048 * 2352;

/// What extracting one archive entry writes, checked by [`check_plan`]
/// before anything is written.
pub(super) struct EntryPlan {
    /// The entry's number, from 1, as `-l` and `-e` show it.
    number: usize,
    /// The names of the files it writes in the output folder.
    names: Vec<String>,
    /// The bytes it writes, from its manifest.
    pub(super) size: u64,
    /// Whether it's a disc written as its original files, whose names
    /// come from its CUE sheet rather than the table of contents.
    split: bool,
}

impl EntryPlan {
    /// Plans entry `index` (from 0), named `name` in the table of
    /// contents, which lists it as `listed` bytes. `size` is the size its
    /// manifest gives.
    ///
    /// # Errors
    ///
    /// Returns `CliError::DataIntegrity` if `size` isn't `listed`: the
    /// archive contradicts itself, so it's damaged.
    pub(super) fn new(
        index: usize,
        names: Vec<String>,
        size: u64,
        listed: u64,
    ) -> Result<Self, CliError> {
        let number = index + 1;
        if size != listed {
            return Err(CliError::DataIntegrity(format!(
                "entry {number} ({}) is listed as {listed} bytes, but its \
                manifest gives {size}",
                names.join(", ")
            )));
        }
        Ok(Self { number, names, size, split: false })
    }
}

/// The name of the CUE sheet written beside a disc's BIN: the BIN's name
/// with a `.bin` extension, in any case, replaced by `.cue`, or with
/// `.cue` appended to any other name. The two never share a name.
fn cue_name(bin_name: &str) -> String {
    if has_extension(Path::new(bin_name), "bin") {
        Path::new(bin_name)
            .with_extension("cue")
            .to_string_lossy()
            .into_owned()
    } else {
        format!("{bin_name}.cue")
    }
}

/// The files a disc is extracted to, with their lengths in bytes: the
/// files it was compressed from, with their original names, or one BIN
/// named after the disc, of `size` bytes. Returns whether it's split too.
///
/// A disc is split with `split_bins`, or always if it keeps its layout: a
/// GD-ROM or a disc with sessions (see `DiscManifest::keeps_layout`). A
/// disc without a file layout, from an archive older than format 2.1,
/// can't be split.
///
/// # Errors
///
/// Returns `CliError::UnsplittableDisc` if an original file name can't be
/// used as a file name, or `CliError::DataIntegrity` if the files' lengths
/// don't add up to `size`.
fn disc_parts<H>(
    manifest: &DiscManifest<H>,
    entry: &SSMDTocEntry,
    size: u64,
    split_bins: bool,
) -> Result<(Vec<(String, u64)>, bool), CliError> {
    let joined = || Ok((vec![(entry.filename.clone(), size)], false));
    let keeps_layout = manifest.keeps_layout();
    let kind = if manifest.is_gdrom() { "GD-ROMs" } else { "discs with sessions" };
    if manifest.files.is_empty() {
        if split_bins {
            info!(
                "{}: the archive predates stored file layouts, so the disc \
                is extracted as one BIN.",
                entry.filename
            );
        }
        return joined();
    }
    if !split_bins && !keeps_layout {
        return joined();
    }
    if keeps_layout && !split_bins {
        info!("{}: {kind} are extracted as their original files.", entry.filename);
    }

    let mut parts = Vec::with_capacity(manifest.files.len());
    for file in &manifest.files {
        check_entry_name(&file.name).map_err(|err| CliError::UnsplittableDisc {
            disc: entry.filename.clone(),
            reason: err.to_string(),
            hint: if keeps_layout {
                "GD-ROMs and discs with sessions are only extracted as \
                their original files."
            } else {
                "Extract it without --split-bins to get one BIN."
            },
        })?;
        parts.push((file.name.clone(), u64::from(file.sector_count) * 2352));
    }
    let total = parts.iter().fold(0_u64, |total, (_, len)| total.saturating_add(*len));
    if total != size {
        return Err(CliError::DataIntegrity(format!(
            "{}'s files add up to {total} bytes, but the disc is {size}",
            entry.filename
        )));
    }
    Ok((parts, true))
}

/// Checks everything extraction will write before it writes anything, and
/// prints the total size.
///
/// Every name must be usable as a file name, and no two may be the same,
/// even ignoring case, or one file would replace another on Windows and
/// macOS. That holds even with `--force`, which permits replacing the
/// user's files, not the archive's own. With [`ExistingFile::Refuse`], no
/// name may already be in `out_dir`.
///
/// # Errors
///
/// Returns `ParsingError::InvalidEntryName` (inside
/// `CliError::SpriteShrinkError`) for an unusable name,
/// `CliError::ClashingDiscFiles` for a name a disc's original files share
/// with another file, `CliError::ClashingNames` for any other two entries
/// writing one name, or
/// `CliError::FilesExist` listing every name already in `out_dir`.
///
/// # Returns
///
/// The bytes the entries write.
fn check_plan(
    out_dir: &Path,
    plans: &[EntryPlan],
    existing: ExistingFile,
) -> Result<u64, CliError> {
    let mut seen: HashMap<String, (&EntryPlan, &str)> = HashMap::new();
    for plan in plans {
        for name in &plan.names {
            check_entry_name(name).map_err(SpriteShrinkError::from)?;
            if let Some((other, other_name)) =
                seen.insert(name.to_lowercase(), (plan, name))
            {
                let clash = format!(
                    "entry {} writes {other_name:?} and entry {} writes \
                    {name:?}",
                    other.number,
                    plan.number
                );
                /*Two discs' original files can share names, such as
                track01.bin, in a valid archive. Names in the table of
                contents are unique, so a clash means damage.*/
                return Err(if plan.split || other.split {
                    CliError::ClashingDiscFiles(clash)
                } else {
                    CliError::ClashingNames(clash)
                });
            }
        }
    }

    if existing == ExistingFile::Refuse {
        let present: Vec<String> = plans
            .iter()
            .flat_map(|plan| &plan.names)
            .map(|name| out_dir.join(name))
            .filter(|path| symlink_metadata(path).is_ok())
            .map(|path| format!("  {}", path.display()))
            .collect();
        if !present.is_empty() {
            return Err(CliError::FilesExist(present.join("\n")));
        }
    }

    let total = plans
        .iter()
        .fold(0_u64, |total, plan| total.saturating_add(plan.size));
    println!("Extracting {} entries, {total} bytes.", plans.len());
    Ok(total)
}

/// Warns about temp files an interrupted run left for any file `plans`
/// writes in `out_dir`. Called before this run makes a temp file of its
/// own.
fn warn_about_leftovers(out_dir: &Path, plans: &[EntryPlan]) {
    let paths: Vec<PathBuf> = plans
        .iter()
        .flat_map(|plan| &plan.names)
        .map(|name| out_dir.join(name))
        .collect();
    warn_about_leftover_temps(paths.iter().map(PathBuf::as_path));
}

/// Checks `plans` against `out_dir` and gets the folder ready, before
/// anything is written: [`check_plan`], a warning about leftover temp
/// files, the folder itself (it must exist unless `existing` is
/// `Replace`, as with `-f`), and the free space. Then creates the folder.
///
/// The free space needed up front is the total less what the files being
/// replaced use now: entries are written one at a time, and each rename
/// frees the old file before the next entry starts.
///
/// # Errors
///
/// [`check_plan`]'s errors, `CliError::InvalidOutputPath` if `out_dir`
/// doesn't exist and may not be created, `CliError::NotEnoughSpace`, or
/// an I/O error creating the folder.
///
/// # Returns
///
/// The bytes the entries write.
fn prepare_out_dir(
    out_dir: &Path,
    plans: &[EntryPlan],
    existing: ExistingFile,
) -> Result<u64, CliError> {
    let total = check_plan(out_dir, plans, existing)?;
    warn_about_leftovers(out_dir, plans);

    if !out_dir.exists() && existing == ExistingFile::Refuse {
        return Err(CliError::InvalidOutputPath());
    }
    //Before anything is written, so a run that can't fit writes nothing.
    check_free_space(out_dir, total.saturating_sub(replaced_bytes(out_dir, plans)))?;
    create_dir_all(out_dir)?;
    Ok(total)
}

/// The bytes the regular files `plans` will replace in `out_dir` use now.
/// A replaced symbolic link frees nothing, so it isn't counted. Files with
/// other hard links make this too large, so the check that uses it can
/// only let through a run that later runs short, never refuse one that
/// fits.
fn replaced_bytes(out_dir: &Path, plans: &[EntryPlan]) -> u64 {
    plans
        .iter()
        .flat_map(|plan| &plan.names)
        .filter_map(|name| symlink_metadata(out_dir.join(name)).ok())
        .filter(std::fs::Metadata::is_file)
        .fold(0, |sum, metadata| sum.saturating_add(metadata.len()))
}

/// Executes the file extraction process from an archive.
///
/// This is the main entry point for the extraction operation. It reads an
/// archive's metadata, including the header, manifest, and chunk index.
/// It then extracts the specific files requested by the user, identified
/// by their ROM indices. Files are extracted one after another. Within an
/// SSMC file, chunks are decoded on several threads and written in order.
///
/// # Arguments
///
/// * `file_path`: A `Path` pointing to the source archive file.
/// * `out_dir`: A `Path` for the directory where extracted files will
///   be written.
/// * `rom_indices`: Zero-based positions in the archive's table of contents
///   of the files to extract, as `parse_rom_indices` returns them.
/// * `args`: A reference to the main `Args` struct: `force`, and `threads`
///   for the number of threads decoding SSMC chunks (0 or unset uses every
///   core).
///
/// # Returns
///
/// A `Result` which is:
/// - `Ok(())` if all requested files are extracted successfully.
/// - `Err(CliError)` if any part of the process fails.
///
/// # Errors
///
/// This function can return an error in several cases, including:
/// - `CliError` variants if reading the archive's header, manifest, or
///   chunk data fails.
/// - `CliError::InvalidRomIndex` if a requested ROM index does not exist
///   in the archive.
/// - Any error propagated from the decompression or file writing stages.
pub fn run_extraction(
    file_path: &Path,
    out_dir: &Path,
    rom_indices: &[usize],
    args: &Args,
    running: Arc<AtomicBool>,
) -> Result<(), CliError> {
    /*Get and store the parsed header from the target archive file.*/
    let header = get_file_header(file_path)?;

    /*The header was already checked when it was parsed, so this only turns
    the byte into a `HashType`. The match has no catch-all arm, so a new
    hash type doesn't compile until it's handled here.*/
    match HashType::try_from(header.hash_type)? {
        HashType::Xxh3_64 => dispatch_extraction::<u64>(
            file_path,
            out_dir,
            &header,
            rom_indices,
            args,
            running
        ),
        HashType::Xxh3_128 => dispatch_extraction::<u128>(
            file_path,
            out_dir,
            &header,
            rom_indices,
            args,
            running
        ),
    }
}

fn dispatch_extraction<H>(
    file_path: &Path,
    out_dir: &Path,
    header: &FileHeader,
    rom_indices: &[usize],
    args: &Args,
    running: Arc<AtomicBool>,
) -> Result<(), CliError>
where
    H: Hashable +
        Display +
        Eq +
        Hash +
        Ord +
        Serialize +
        for<'de> Deserialize<'de> +
        for<'de> Decode<'de>,
{
    match header.format_id {
        SSMC_UID => {
            //Read and parse all metadata before the compressed data.
            let prefix = get_ssmc_prefix::<H>(file_path, header)?;

            extract_ssmc_data::<H>(
                file_path,
                out_dir,
                rom_indices,
                &prefix,
                args,
                running
            )?
        },
        SSMD_UID => {
            //Read and parse all metadata before the audio and data blobs.
            let prefix = get_ssmd_prefix::<H>(file_path, header)?;

            extract_ssmd_data::<H>(
                file_path,
                out_dir,
                rom_indices,
                prefix,
                args,
                running
            )?;

        }
        _ => {
            return Err(CliError::InvalidFormatID(header.format_id))
        }
    }

    Ok(())
}

/// Entry `index` (from 0) of an SSMC archive: its manifest and its table
/// of contents entry.
///
/// # Errors
///
/// Returns `CliError::InvalidRomIndex` if the archive has no entry
/// `index`.
pub(super) fn ssmc_entry<'a, H>(
    manifests: &'a [CheckedManifest<H>],
    toc: &'a [SSMCTocEntry],
    index: usize,
) -> Result<(&'a FileManifestParent<H>, &'a SSMCTocEntry), CliError> {
    manifests.get(index)
        .map(CheckedManifest::manifest)
        .zip(toc.get(index))
        .ok_or_else(|| CliError::InvalidRomIndex(format!(
            "ROM index {} is out of bounds.",
            index + 1
        )))
}

/// Decodes the file `fmp` describes from an SSMC archive and passes its
/// bytes to `write` in order. Each chunk is checked against its stored hash
/// as it's decoded, on `worker_count` threads (0 uses every core).
///
/// # Errors
///
/// Returns `write`'s error as it was raised; `CliError::Cancelled` once
/// `running` is false; `CliError::InternalError` for a chunk missing from
/// the chunk index; or `CliError::SpriteShrinkError` if a chunk doesn't
/// decompress, or doesn't decompress to the bytes its hash says, or if a
/// decoding thread can't be started or panics.
pub(super) fn decode_ssmc_file<H>(
    archive: &ArchiveFile,
    prefix: &ParsedSSMC<H>,
    fmp: &FileManifestParent<H>,
    worker_count: usize,
    running: &AtomicBool,
    mut write: impl FnMut(&[u8]) -> Result<(), CliError>,
) -> Result<(), CliError>
where
    H: Hashable + Display + Eq + Hash,
{
    /*The library passes on a callback's error as its message only. Keep
    the error itself, so the user sees it as it was raised (an I/O error
    stays an I/O error).*/
    let callback_error = Cell::new(None);
    let keep = |e: CliError| {
        let stand_in = if e.is_cancelled() {
            CliError::Cancelled
        } else {
            CliError::InternalError(e.to_string())
        };
        callback_error.set(Some(e));
        stand_in
    };

    let read_chunks = |chunks: &[SSAChunkMeta<H>]| {
        if !running.load(Ordering::SeqCst) {
            return Err(keep(CliError::Cancelled));
        }

        chunks.iter().map(|scm| {
            let location = prefix.chunk_index.get(&scm.hash)
                .ok_or_else(|| CliError::InternalError(format!(
                    "Decompression failed: Missing chunk with hash {}",
                    scm.hash
                )))?;

            //The chunk index already holds absolute file offsets.
            archive.read(location.offset, location.compressed_length as usize)
        }).collect::<Result<_, _>>().map_err(keep)
    };

    let write_chunk = |data: &[u8]| {
        if !running.load(Ordering::SeqCst) {
            return Err(keep(CliError::Cancelled));
        }
        write(data).map_err(keep)
    };

    decompress_chunks_with(
        worker_count,
        &prefix.dictionary,
        &fmp.chunk_metadata,
        read_chunks,
        write_chunk,
    ).map_err(|e| callback_error.take().unwrap_or_else(|| CliError::from(e)))
}

/// Generic implementation of the file extraction process.
///
/// This function is parameterized over the hash type `H` and contains the
/// core logic for reading the manifest and chunk index, decompressing chunks,
/// and writing the final files to disk. It handles the creation of the
/// output directory, validates ROM indices against the manifest, and ensures
/// data integrity through hash verification. Each file is first written to
/// a temporary file in `out_dir` and renamed to its final name once
/// complete and flushed, so an error or cancellation leaves no partial file
/// (see [`write_via_temp`]).
///
/// # Type Parameters
///
/// * `H`: A type parameter that must implement `Hashable`, `Ord`, `Display`,
///   `Serialize`, `Deserialize<'de>`, `Eq`, and `Hash`. This generic parameter
///   represents the hash type used within the archive (e.g., `u64` or `u128`).
///
/// # Arguments
///
/// * `file_path`: A `Path` pointing to the source archive file from which
///   data will be extracted.
/// * `out_dir`: A `Path` for the directory where extracted files will be
///   written. If the directory does not exist, it will be created, unless
///   `args.force` is false and the directory does not exist, in which case
///   an `InvalidOutputPath` error is returned.
/// * `rom_indices`: Zero-based positions in the table of contents of the
///   files to extract.
/// * `prefix`: The archive's parsed metadata: TOC, manifest, dictionary,
///   and a chunk index holding absolute file offsets.
/// * `args`: A reference to the main `Args` struct: `force`, and `threads`
///   for the number of decoding threads (0 or unset uses every core).
/// * `running`: An `Arc<AtomicBool>` used to signal and check for
///   cancellation of the extraction process.
///
/// # Returns
///
/// A `Result` which is:
/// - `Ok(())` if all requested files are extracted successfully.
/// - `Err(CliError)` if any part of the process fails.
///
/// # Errors
///
/// This function can return an error in several cases, including:
/// - `CliError::DataIntegrity`, `CliError::ClashingNames` or
///   `CliError::FilesExist` from the checks [`check_plan`] and
///   [`EntryPlan::new`] make before anything is written.
/// - `CliError::InvalidOutputPath` if `out_dir` does not exist and `args.force`
///   is false.
/// - `CliError::InvalidRomIndex` if a requested ROM index is out of bounds
///   of the file manifest.
/// - `CliError::InternalError` if a chunk hash is found in the manifest but
///   is missing from the chunk index, or if an unsupported hash type is
///   encountered.
/// - `CliError::SpriteShrinkError` if a chunk doesn't decompress, or doesn't
///   decompress to the bytes its hash says, or if a decoding thread can't be
///   started or panics.
/// - `CliError::Cancelled` if the `running` flag is set to `false` during
///   the extraction process.
/// - Any `std::io::Error` that occurs during file creation, writing, or
///   renaming operations.
fn extract_ssmc_data<H>(
    file_path: &Path,
    out_dir: &Path,
    rom_indices: &[usize],
    prefix: &ParsedSSMC<H>,
    args: &Args,
    running: Arc<AtomicBool>,
) -> Result<(), CliError>
where
    H: Hashable +
        Display +
        Eq +
        Hash +
        Ord +
        Serialize +
        for<'de> Deserialize<'de> +
        for<'de> Decode<'de>,
{
    let ParsedSSMC { toc, manifests: file_manifest, .. } = prefix;

    let existing = ExistingFile::from_force(args.force);
    let plans = rom_indices
        .iter()
        .map(|&index| {
            let (fmp, entry) = ssmc_entry(file_manifest, toc, index)?;
            let size = fmp.chunk_metadata.iter().fold(0_u64, |total, chunk| {
                total.saturating_add(chunk.length.into())
            });
            EntryPlan::new(
                index,
                vec![entry.filename.clone()],
                size,
                entry.uncompressed_size,
            )
        })
        .collect::<Result<Vec<_>, CliError>>()?;
    let total = prepare_out_dir(out_dir, &plans, existing)?;

    /*One handle serves every read. Reads give their own offsets, so the
    file has no shared position to keep in step.*/
    let archive = ArchiveFile::open(file_path)?;
    let worker_count = args.threads.unwrap_or(0);
    let bar = byte_bar(shows_progress(args), total, "Extracting files...");

    for (&index, plan) in rom_indices.iter().zip(&plans) {
        let (fmp, entry) = ssmc_entry(file_manifest, toc, index)?;

        /*The prefix parser has checked every name already. Check again
        here, where a bad name would write outside out_dir.*/
        check_entry_name(&entry.filename).map_err(SpriteShrinkError::from)?;
        let final_output_path = out_dir.join(&entry.filename);
        //Again for each file, as the free space can change during the run.
        check_free_space(out_dir, plan.size)?;

        /*Each file is written to a temp file and renamed once every chunk
        has passed its hash check, so a failed or cancelled run leaves no
        partial file.*/
        let buffer_size = FILE_WRITE_BUFFER_SIZE;
        write_via_temp(&final_output_path, existing, buffer_size, |writer| {
            decode_ssmc_file(&archive, prefix, fmp, worker_count, &running, |data| {
                writer.write_all(data)?;
                bar.inc(data.len() as u64);
                Ok(())
            })
        })?;

        debug!("{} extracted successfully", entry.filename);
    }
    bar.finish_with_message("Extraction complete.");

    Ok(())
}


/// Disc `index` (from 0) of an SSMD archive: its manifest and its table
/// of contents entry.
///
/// # Errors
///
/// Returns `CliError::InvalidRomIndex` if the archive has no disc `index`.
pub(super) fn ssmd_entry<'a, H>(
    manifests: &'a [DiscManifest<H>],
    toc: &'a [SSMDTocEntry],
    index: usize,
) -> Result<(&'a DiscManifest<H>, &'a SSMDTocEntry), CliError> {
    manifests.get(index).zip(toc.get(index)).ok_or_else(|| {
        CliError::InvalidRomIndex(format!(
            "Disc index {} is out of bounds.",
            index + 1
        ))
    })
}

/// The bytes a disc rebuilds to, from its manifest's sector count.
pub(super) fn disc_size<H>(manifest: &DiscManifest<H>) -> u64 {
    let sectors = manifest.rle_sector_map.runs.iter().fold(0_u64, |total, run| {
        total.saturating_add(run.0.into())
    });
    sectors.saturating_mul(2352)
}

fn extract_ssmd_data<H> (
    file_path: &Path,
    out_dir: &Path,
    disc_indices: &[usize],
    prefix: ParsedSSMD<H>,
    args: &Args,
    running: Arc<AtomicBool>,
) -> Result<(), CliError>
where
    H: Hashable +
        Display +
        Eq +
        Hash +
        Ord +
        Serialize +
        for<'de> Deserialize<'de> +
        for<'de> Decode<'de>,
{
    let ParsedSSMD {
        toc,
        disc_manifests,
        data_dictionary: dictionary,
        indices,
        subheader_table,
        exception_blob,
        ..
    } = prefix;

    let disc_entry = |index: usize| ssmd_entry(&disc_manifests, &toc, index);
    let existing = ExistingFile::from_force(args.force);
    let mut plans = Vec::with_capacity(disc_indices.len());
    let mut layouts = Vec::with_capacity(disc_indices.len());
    for &index in disc_indices {
        let (dm, entry) = disc_entry(index)?;
        let size = disc_size(dm);
        let (parts, split) = disc_parts(dm, entry, size, args.split_bins)?;
        let mut names: Vec<String> =
            parts.iter().map(|(name, _)| name.clone()).collect();
        names.push(cue_name(&entry.filename));
        let mut plan = EntryPlan::new(index, names, size, entry.uncompressed_size)?;
        plan.split = split;
        plans.push(plan);
        layouts.push((parts, split));
    }
    let total = prepare_out_dir(out_dir, &plans, existing)?;

    debug!("Opening archive...");
    let archive_file = ArchiveFile::open(file_path)?;
    let read_stored = |location: ChunkLocation| {
        archive_file.read(
            location.offset,
            location.compressed_length as usize
        )
    };

    let bar = byte_bar(shows_progress(args), total, "Extracting discs...");

    debug!("Beginning extraction loop...");
    for ((&index, (parts, split)), plan) in disc_indices.iter().zip(layouts).zip(&plans) {
        let (dm, entry) = disc_entry(index)?;
        //Again for each disc, as the free space can change during the run.
        check_free_space(out_dir, plan.size)?;

        /*The prefix parser has checked every disc name already, and
        disc_parts each original file name. Check again here, where a bad
        name would write outside out_dir.*/
        check_entry_name(&entry.filename).map_err(SpriteShrinkError::from)?;
        let parts = parts
            .into_iter()
            .map(|(name, len)| {
                check_entry_name(&name).map_err(SpriteShrinkError::from)?;
                Ok((out_dir.join(name), len))
            })
            .collect::<Result<Vec<_>, CliError>>()?;

        let cue_content = if split {
            generate_split_cue_string(dm).ok_or_else(|| CliError::InternalError(
                "a disc without a file layout was to be split".to_string()
            ))?
        } else {
            generate_cue_string(dm, &entry.filename)
                .map_err(|e| CliError::InternalError(
                    format!("Failed to generate CUE sheet: {}", e)
                ))?
        };

        /*The BIN files and then the CUE sheet are written to temp files
        and renamed when complete, so a failed or cancelled run leaves no
        partial file.*/
        let buffer_size = DISC_WRITE_BUFFER_SIZE;
        write_split_via_temp(&parts, existing, buffer_size, |writer| {
            write_disc(
                dm,
                &indices,
                &dictionary,
                read_stored,
                &exception_blob,
                &subheader_table,
                writer,
                args.threads.unwrap_or(0),
                || !running.load(Ordering::SeqCst),
                |bytes| bar.inc(bytes),
            )
            .map_err(CliError::from)
        })?;

        let cue_path = out_dir.join(cue_name(&entry.filename));
        write_via_temp(&cue_path, existing, cue_content.len(), |writer| {
            writer.write_all(cue_content.as_bytes()).map_err(CliError::from)
        })?;

        debug!("{} extracted successfully", entry.filename);
    }
    bar.finish_with_message("Extraction complete.");

    Ok(())
}


#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn plan(number: usize, names: &[&str]) -> EntryPlan {
        EntryPlan {
            number,
            names: names.iter().map(ToString::to_string).collect(),
            size: 0,
            split: false,
        }
    }

    /*With -f, the up-front space check asked for the whole total, though
    each rename frees the old file before the next entry is written.*/
    #[test]
    fn the_files_being_replaced_are_counted_as_freed() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.bin"), [0_u8; 10]).unwrap();
        std::fs::write(tmp.path().join("b.bin"), [0_u8; 7]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.path().join("a.bin"), tmp.path().join("link.bin"))
            .unwrap();
        let plans = [plan(1, &["a.bin", "new.bin"]), plan(2, &["b.bin", "link.bin"])];

        // A symbolic link frees nothing; a new name has nothing to free.
        assert_eq!(replaced_bytes(tmp.path(), &plans), 17);
    }

    #[test]
    fn a_cue_sheet_is_named_after_its_bin() {
        for (bin, cue) in [
            ("disc.bin", "disc.cue"),
            ("DISC.BIN", "DISC.cue"),
            ("x.cue", "x.cue.cue"),
            ("x.iso", "x.iso.cue"),
            ("disc", "disc.cue"),
        ] {
            assert_eq!(cue_name(bin), cue, "{bin}");
        }
    }

    #[test]
    fn an_entry_whose_manifest_and_toc_disagree_is_refused() {
        EntryPlan::new(0, vec!["a.bin".to_string()], 10, 10).unwrap();

        let result = EntryPlan::new(1, vec!["b.bin".to_string()], 10, 11);
        assert!(
            matches!(&result, Err(CliError::DataIntegrity(m)) if m.contains("entry 2 (b.bin)")),
            "{:?}",
            result.err()
        );
    }

    /*Names that one folder can't hold apart are refused, with --force too:
    the same name, the same ignoring case, and one disc's BIN on another's
    CUE.*/
    #[test]
    fn entries_writing_one_name_are_refused_even_with_force() {
        let tmp = TempDir::new().unwrap();
        for plans in [
            [plan(1, &["a.bin"]), plan(2, &["a.bin"])],
            [plan(1, &["a.bin"]), plan(2, &["A.BIN"])],
            [plan(1, &["x.bin", "x.cue"]), plan(2, &["x.cue", "x.cue.cue"])],
        ] {
            let result = check_plan(tmp.path(), &plans, ExistingFile::Replace);
            assert!(
                matches!(&result, Err(CliError::ClashingNames(m)) if m.contains("entry 1")),
                "{:?}: {result:?}",
                plans.map(|p| p.names)
            );
        }

        // A disc written as its original files can share a name with
        // another file in a valid archive.
        let mut split = plan(2, &["track01.bin", "b.cue"]);
        split.split = true;
        let result = check_plan(
            tmp.path(),
            &[plan(1, &["track01.bin"]), split],
            ExistingFile::Replace,
        );
        assert!(matches!(&result, Err(CliError::ClashingDiscFiles(_))), "{result:?}");

        let distinct = [plan(1, &["a.bin"]), plan(2, &["b.bin", "b.cue"])];
        check_plan(tmp.path(), &distinct, ExistingFile::Refuse).unwrap();
    }

    #[test]
    fn every_name_already_in_the_folder_is_listed() {
        let tmp = TempDir::new().unwrap();
        fs_write(tmp.path(), "a.bin");
        fs_write(tmp.path(), "b.cue");
        let plans = [plan(1, &["a.bin"]), plan(2, &["b.bin", "b.cue"])];

        let result = check_plan(tmp.path(), &plans, ExistingFile::Refuse);
        let Err(CliError::FilesExist(listed)) = &result else {
            panic!("{result:?}");
        };
        assert!(listed.contains("a.bin") && listed.contains("b.cue"), "{listed}");
        assert!(!listed.contains("b.bin"), "{listed}");

        check_plan(tmp.path(), &plans, ExistingFile::Replace).unwrap();
    }

    fn fs_write(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), b"x").unwrap();
    }
}
