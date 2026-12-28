//! Compresses CD and GD-ROM disc images into an SSMD archive: sorting each
//! sector into audio, data or an exception, cutting the data into chunks
//! and the audio into blocks, keeping each unique one until it's
//! compressed, checking that every disc rebuilds from them, and
//! compression.
//!
//! The library does no I/O. The host parses each disc's CUE sheet with
//! [`parse_cue_sheet`], gives the size of each file the sheet names and
//! one callback that reads bytes from those files, and receives the
//! compressed data through a write callback.

use std::{
    collections::HashSet,
    error::Error,
    hash::Hasher,
    io::{self, Read},
    iter,
    num::NonZeroUsize,
    ops::Range,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

use dashmap::{DashMap, mapref::entry::Entry};
use fastcdc::v2020::{Normalization, StreamCDC};
use sprite_shrink::{
    MAX_DICTIONARY_SIZE, MAX_WINDOW_SIZE, MIN_WINDOW_SIZE, SS_SEED,
    ArchiveBuilder, ChunkHasher, ChunkLocation, ChunkOptions, ChunkStorage,
    CompressOptions, CompressedArchive, Hashable, IsCancelled, Progress,
    SizeEstimator, SpriteShrinkError, check_entry_name,
};
use thiserror::Error;
use xxhash_rust::xxh3::Xxh3;

use crate::{
    analyze::file_sector_counts,
    cue_parser::parse_cue,
    disc_reader::SECTOR_LEN,
    encode::{
        SSMDPrefix, build_ssmd_prefix, ssmd_audio_order, ssmd_data_order,
        ssmd_metadata_len,
    },
    flac::compress_audio_blocks,
    lib_error_handling::SpriteShrinkCDError,
    lib_structs::{
        ContentBlock, CueSheet, DataChunkLayout, DiscFile, DiscManifest,
        ExceptionRegistry, RleSectorMap, SSMDTocEntry, SectorMapResult,
        SectorType, SubHeaderEntry, SubheaderRegistry,
    },
    mapper::{DiscMapper, SectorDataProvider, disc_files, rle_encode_map},
    reconstruction::{ReconstructionError, verify_disc_integrity},
};

/// Errors from compressing discs.
#[derive(Debug, Error)]
pub enum CompressError {
    /// The window size is outside [`MIN_WINDOW_SIZE`] to
    /// [`MAX_WINDOW_SIZE`].
    #[error(
        "Window size {0} is outside the supported range \
        ({MIN_WINDOW_SIZE} to {MAX_WINDOW_SIZE} bytes)"
    )]
    InvalidWindowSize(u64),

    /// The dictionary size is more than [`MAX_DICTIONARY_SIZE`], or than a
    /// 32-bit target can address.
    #[error(
        "Dictionary size {0} is more than this build supports \
        (at most {MAX_DICTIONARY_SIZE} bytes)"
    )]
    InvalidDictionarySize(u64),

    /// Two discs have names that are the same ignoring case. Extraction
    /// writes each disc as `<name>.bin` and `<name>.cue`, and Windows and
    /// macOS would put both in one file.
    #[error("Two discs are named {0:?}, ignoring case")]
    DuplicateDiscName(String),

    /// A disc that is only extracted as its original files (a GD-ROM, or a
    /// disc with sessions) has a file that can't be written back under its
    /// name, so the disc could be archived but never extracted.
    #[error(
        "{disc}: {problem} GD-ROMs and discs with sessions are only \
        extracted as their original files."
    )]
    UnusableFileNames { disc: String, problem: OriginalFilesProblem },

    /// A disc gives a different number of file sizes than its CUE sheet
    /// has `FILE` lines.
    #[error("{disc}: {sizes} file sizes were given for {files} FILE lines")]
    FileCountMismatch { disc: String, sizes: usize, files: usize },

    /// A chunk read again from a disc's files no longer has the hash it
    /// had when it was cut: the files changed during the run.
    #[error("{0} changed while it was being compressed")]
    InputChanged(String),

    /// A disc doesn't rebuild from the stored chunks and blocks: two
    /// different chunks with one hash, or a fault in the library.
    #[error(
        "{disc} doesn't rebuild: its stored hash is {stored}, the \
        rebuilt disc's is {rebuilt}"
    )]
    DiscDoesNotRebuild { disc: String, stored: String, rebuilt: String },

    /// A worker thread panicked.
    #[error("A worker thread panicked")]
    WorkerPanicked,

    /// The library's own bookkeeping failed.
    #[error("Internal error: {0}")]
    Internal(String),
}

/// Why a disc can't be extracted as its original files, under their own
/// names beside its CUE sheet. Extraction applies the same checks.
#[derive(Debug, Error)]
pub enum OriginalFilesProblem {
    /// A `FILE` name fails [`check_entry_name`].
    #[error("{0}")]
    UnusableName(#[source] SpriteShrinkError),

    /// A `FILE` name is used twice, or by the CUE sheet, ignoring case.
    #[error(
        "Its FILE name {0:?} is used twice, or by the CUE sheet, \
        ignoring case."
    )]
    RepeatedName(String),
}

/// One disc to compress.
///
/// # Fields
///
/// * `sheet`: The disc's CUE sheet, from [`parse_cue_sheet`]. Its
///   `source_filename` is the disc's name in the archive.
/// * `file_sizes`: The size in bytes of each file the sheet's `FILE` lines
///   name, in the sheet's order.
/// * `collection_id`: The group the disc belongs to, such as the discs of
///   one game, or [`NO_COLLECTION`](crate::NO_COLLECTION).
#[derive(Clone, Debug)]
pub struct DiscInput {
    pub sheet: CueSheet,
    pub file_sizes: Vec<u64>,
    pub collection_id: u8,
}

/// Progress of [`ChunkedDiscs::compress`].
#[derive(Clone, Debug)]
pub enum SsmdProgress {
    /// FLAC compression of the audio blocks has started. Not reported when
    /// the discs have no audio.
    Audio { total_blocks: u64 },
    /// One audio block has been compressed and written.
    AudioBlockCompressed,
    /// The data chunks' compressor's report.
    Data(Progress),
}

/// Parses the CUE sheet `text` of the disc called `name`. The sheet's
/// `FILE` lines name the files the host then gives the sizes of and reads
/// for [`chunk_discs`]; their paths are relative to the CUE file's folder.
///
/// # Errors
///
/// `SpriteShrinkCDError::Parse` if the sheet can't be parsed.
pub fn parse_cue_sheet(
    name: &str,
    text: &str,
) -> Result<CueSheet, SpriteShrinkCDError> {
    Ok(parse_cue(name, text)?)
}

/// Why `sheet`'s files can't all be written back under their own names
/// beside its CUE sheet, as extraction as the original files writes them,
/// or `None` if they can.
///
/// [`chunk_discs`] refuses a disc that is only extracted that way
/// ([`CueSheet::keeps_layout`]) if this finds a problem. Any other disc can
/// still be extracted as one BIN or one file per track
/// ([`track_files`](crate::track_files)), named after the disc.
#[must_use]
pub fn original_files_problem(
    sheet: &CueSheet,
) -> Option<OriginalFilesProblem> {
    let mut seen = HashSet::new();
    seen.insert(format!("{}.cue", sheet.source_filename).to_lowercase());
    for file in &sheet.files {
        if let Err(err) = check_entry_name(&file.name) {
            return Some(OriginalFilesProblem::UnusableName(err));
        }
        if !seen.insert(file.name.to_lowercase()) {
            return Some(OriginalFilesProblem::RepeatedName(file.name.clone()));
        }
    }
    None
}

/// Sectors read at a time while a disc is classified: just over 1 MiB.
const READ_BLOCK_SECTORS: usize = 448;

/// How much of a disc is read from the host per read call while it's
/// classified and chunked.
const DISC_READ_SIZE: usize = 256 * 1024;

/// The most bytes read in one call when chunks or blocks that lie end to
/// end on a disc are read back together.
const MAX_MERGED_READ: u64 = 1024 * 1024;

/// How many bytes a disc read adds up between progress reports.
const PROGRESS_STEP: u64 = 1024 * 1024;

/// The sectors in one audio block.
const AUDIO_BLOCK_SECTORS: u32 = 16;

/// The bytes of a raw sector, as a `u64`.
const SECTOR_BYTES: u64 = SECTOR_LEN as u64;

/// Every byte of a sector, as a [`Location`]'s payload.
const WHOLE_SECTOR: (u16, u16) = (0, 2352);
const _: () = assert!(WHOLE_SECTOR.1 as usize == SECTOR_LEN);

/// Where a data chunk or audio block was first found: the disc, the first
/// sector of the region it was cut from, which bytes of each sector the
/// region holds, and its offset and length in the region's bytes.
///
/// A data chunk's region is its run of sectors of one type, and holds each
/// sector's user data. An audio block's region is the whole disc, and holds
/// every byte. Ordered by disc, region and offset, so the first location
/// can be chosen whatever order threads find a chunk in.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Location {
    disc: usize,
    first_sector: u32,
    offset: u64,
    length: u32,
    /// The bytes of each sector in the region: `start..end`.
    payload: (u16, u16),
}

impl Location {
    /// The bytes of each sector the region holds.
    fn payload(self) -> Range<usize> {
        usize::from(self.payload.0)..usize::from(self.payload.1)
    }

    /// The bytes of the region each sector holds.
    fn per_sector(self) -> u64 {
        u64::from(self.payload.1.saturating_sub(self.payload.0))
    }

    /// The first and last sectors on the disc that hold the chunk.
    fn sectors(self) -> Result<(u64, u64), SpriteShrinkCDError> {
        let per_sector = self.per_sector();
        if per_sector == 0 || self.length == 0 {
            return Err(CompressError::Internal(
                "an empty chunk location".to_string(),
            )
            .into());
        }
        let region = u64::from(self.first_sector);
        let end = self.offset + u64::from(self.length) - 1;
        Ok((region + self.offset / per_sector, region + end / per_sector))
    }
}

/// The sizes data runs are cut with: chunks are cut between `min` and
/// `max` bytes, `avg` on average.
#[derive(Clone, Copy, Debug)]
struct ChunkerSizes {
    min: u32,
    avg: u32,
    max: u32,
}

/// A run of sectors of one type on a disc, from sector `start` to the first
/// of another type.
#[derive(Clone, Copy, Debug)]
struct SectorRun {
    disc: usize,
    start: u32,
    sector_type: SectorType,
}

/// What one disc was cut into: the part of its manifest that depends on
/// the window size.
struct DiscCuts<H> {
    data_stream_layout: Vec<DataChunkLayout<H>>,
    audio_block_map: Vec<ContentBlock<H>>,
    new_data: u64,
    new_audio: u64,
}

/// `value` as an index or length in memory.
fn in_memory(value: u64) -> Result<usize, SpriteShrinkCDError> {
    usize::try_from(value).map_err(|error| {
        CompressError::Internal(format!(
            "{value} bytes don't fit in memory: {error}"
        ))
        .into()
    })
}

/// The unique chunks or blocks, keyed by hash.
enum Store<H> {
    Memory(DashMap<H, Vec<u8>, ChunkHasher>),
    Source(DashMap<H, Location, ChunkHasher>),
}

impl<H: Hashable> Store<H> {
    fn new(storage: ChunkStorage) -> Self {
        match storage {
            ChunkStorage::Memory => {
                Self::Memory(DashMap::with_hasher(ChunkHasher::default()))
            }
            ChunkStorage::Source => {
                Self::Source(DashMap::with_hasher(ChunkHasher::default()))
            }
        }
    }

    /// Adds a chunk found at `location`, whose bytes `data` gives if the
    /// store keeps them. The first copy of a hash is kept; in `Source` mode
    /// the location kept is the lowest, so it doesn't depend on which thread
    /// got there first. Returns whether the hash was new.
    fn insert(
        &self,
        hash: H,
        data: impl FnOnce() -> Vec<u8>,
        location: Location,
    ) -> bool {
        /*Most repeats are already stored, and a lookup takes only a shared
        lock on the map's shard, where `entry` takes it exclusively. Each
        lookup's guard is gone before `entry` locks the same shard.*/
        let stored = match self {
            Self::Memory(map) => map.contains_key(&hash),
            Self::Source(map) => {
                map.get(&hash).is_some_and(|stored| location >= *stored)
            }
        };
        if stored {
            return false;
        }
        match self {
            Self::Memory(map) => match map.entry(hash) {
                Entry::Vacant(entry) => {
                    entry.insert(data());
                    true
                }
                Entry::Occupied(_) => false,
            },
            Self::Source(map) => match map.entry(hash) {
                Entry::Vacant(entry) => {
                    entry.insert(location);
                    true
                }
                Entry::Occupied(mut entry) => {
                    if location < *entry.get() {
                        entry.insert(location);
                    }
                    false
                }
            },
        }
    }
}

/// Which store a fetch reads from.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Data,
    Audio,
}

/// The discs and the host's callbacks, shared by the analysed discs and
/// every chunking of them.
struct Inputs<R, C> {
    discs: Vec<DiscInput>,
    /// Where each disc's files end in the disc, as `discs` lists them.
    file_ends: Vec<Vec<u64>>,
    read: R,
    cancelled: C,
}

/// What the chunked discs share with the fetch callbacks given to
/// verification and the compressors, which must own what they use.
struct Shared<H, R, C> {
    inputs: Arc<Inputs<R, C>>,
    data: Store<H>,
    audio: Store<H>,
}

/// What classifying one disc found. None of it depends on the window
/// size: it's the disc's manifest without the data layout and audio
/// blocks, with the subheader and exception IDs already in their sorted
/// order.
struct DiscAnalysis {
    /// The disc's index in the inputs.
    disc: usize,
    files: Vec<DiscFile>,
    lba_map: Vec<(u32, u32)>,
    rle_sector_map: RleSectorMap,
    subheader_index: Vec<SubHeaderEntry>,
    exception_index: Vec<(u32, u32)>,
    integrity_hash: u64,
}

impl DiscAnalysis {
    fn new(
        disc: usize,
        files: Vec<DiscFile>,
        mapped: SectorMapResult,
        integrity_hash: u64,
    ) -> Self {
        Self {
            disc,
            files,
            lba_map: mapped.lba_map,
            rle_sector_map: rle_encode_map(&mapped.sector_map),
            subheader_index: mapped.subheader_index,
            exception_index: mapped.exception_index,
            integrity_hash,
        }
    }
}

/// The first error the chunk store raised while a compressor read from it.
///
/// The compressors pass an error from their read callback on as a message
/// only. So the store gives them a stand-in and keeps the error, which the
/// caller gets back as it was raised: a disc that changed is
/// `InputChanged`, not an external error.
#[derive(Default)]
struct StoreError(OnceLock<SpriteShrinkCDError>);

impl StoreError {
    /// Keeps `error` if it's the first, and returns the stand-in to give
    /// the compressor. A cancellation is passed on as it is: the
    /// compressors keep that.
    fn keep(&self, error: SpriteShrinkCDError) -> SpriteShrinkError {
        if error.is_cancelled() {
            return SpriteShrinkError::Cancelled;
        }
        // Only the first is kept; the compressor stops at it.
        let _not_first = self.0.set(error);
        SpriteShrinkError::External("the chunk store failed".into())
    }

    /// The store's error in place of `error`, the compressor's, if the store
    /// raised one. Once the compressor has returned, `kept` is the only
    /// handle left, so the error can be taken out.
    fn restore(
        kept: Arc<Self>,
        error: SpriteShrinkCDError,
    ) -> SpriteShrinkCDError {
        if error.is_cancelled() {
            return error;
        }
        Arc::into_inner(kept)
            .and_then(|kept| kept.0.into_inner())
            .unwrap_or(error)
    }
}

/// Discs analysed and split into chunks and blocks by [`chunk_discs`] or
/// [`AnalysedDiscs::chunk`], ready to be checked and compressed.
pub struct ChunkedDiscs<H, R, C> {
    shared: Arc<Shared<H, R, C>>,
    /// One entry per disc, sorted by name, without the `.bin` the archive
    /// adds.
    toc: Vec<SSMDTocEntry>,
    /// One manifest per disc, in `toc` order.
    manifests: Vec<DiscManifest<H>>,
    exception_index: Arc<[u64]>,
    exception_blob: Arc<[u8]>,
    subheader_table: Arc<[[u8; 8]]>,
    /// The total size of the unique audio blocks.
    audio_size: u64,
    /// The unique data chunks' order and total size, and
    /// [`ChunkedDiscs::test_compression`]'s last training sample.
    estimator: SizeEstimator<H>,
    /// The prefix's bytes that don't depend on the dictionary size, worked
    /// out by the first trial.
    metadata_len: OnceLock<u64>,
}

impl<H, R, C> std::fmt::Debug for ChunkedDiscs<H, R, C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkedDiscs")
            .field("discs", &self.toc.len())
            .field("data_size", &self.estimator.total_data_size())
            .field("audio_size", &self.audio_size)
            .finish_non_exhaustive()
    }
}

/// A callback's error as a `SpriteShrinkCDError`, keeping a cancellation a
/// cancellation.
fn callback_error<E>(error: E) -> SpriteShrinkCDError
where
    E: Error + IsCancelled + Send + Sync + 'static,
{
    if error.is_cancelled() {
        SpriteShrinkError::Cancelled.into()
    } else {
        SpriteShrinkCDError::External(Box::new(error))
    }
}

/// The error for a stopped run.
fn cancelled() -> SpriteShrinkCDError {
    SpriteShrinkError::Cancelled.into()
}

/// The number of threads `requested` means: itself, or the available
/// parallelism for `0`.
fn worker_count(requested: usize) -> usize {
    if requested == 0 {
        thread::available_parallelism().map_or(1, NonZeroUsize::get)
    } else {
        requested
    }
}

/// Runs `job` for every index in `order` on up to `workers` threads, each
/// taking the next index when it finishes one, and returns each result
/// with its index. Listing the longest jobs first keeps one long job from
/// running alone at the end.
///
/// `job` is given a flag that is set once any job fails, so a long job can
/// stop early; it should then return a cancellation. The first error that
/// isn't a cancellation is returned, or a cancellation if that's all there
/// was.
fn run_jobs<T, F>(
    order: &[usize],
    workers: usize,
    job: F,
) -> Result<Vec<(usize, T)>, SpriteShrinkCDError>
where
    F: Fn(usize, &AtomicBool) -> Result<T, SpriteShrinkCDError> + Sync,
    T: Send,
{
    let count = order.len();
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);

    let outcomes: Vec<_> = thread::scope(|scope| {
        let handles: Vec<_> = (0..workers.min(count).max(1))
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    while !failed.load(Ordering::Relaxed) {
                        let Some(&index) =
                            order.get(next.fetch_add(1, Ordering::Relaxed))
                        else {
                            break;
                        };
                        match job(index, &failed) {
                            Ok(value) => done.push((index, value)),
                            Err(error) => {
                                failed.store(true, Ordering::Relaxed);
                                return Err(error);
                            }
                        }
                    }
                    Ok(done)
                })
            })
            .collect();
        handles.into_iter().map(thread::ScopedJoinHandle::join).collect()
    });

    let mut results = Vec::with_capacity(count);
    let mut stopped = None;
    for outcome in outcomes {
        match outcome {
            Ok(Ok(done)) => results.extend(done),
            Ok(Err(error)) if error.is_cancelled() => stopped = Some(error),
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(CompressError::WorkerPanicked.into()),
        }
    }
    match stopped {
        Some(error) => Err(error),
        None => Ok(results),
    }
}

impl<R, C, E> Inputs<R, C>
where
    R: Fn(usize, usize, u64, &mut [u8]) -> Result<(), E>,
    C: Fn() -> bool,
    E: Error + IsCancelled + Send + Sync + 'static,
{
    /// Checks the discs' names and that each one's file sizes fit its sheet,
    /// before anything is read.
    fn new(
        discs: Vec<DiscInput>,
        read: R,
        cancelled: C,
    ) -> Result<Self, SpriteShrinkCDError> {
        check_disc_names(&discs)?;
        let mut file_ends = Vec::with_capacity(discs.len());
        for disc in &discs {
            sector_counts(disc)?;
            file_ends.push(
                disc.file_sizes
                    .iter()
                    .scan(0_u64, |end, &size| {
                        *end += size;
                        Some(*end)
                    })
                    .collect(),
            );
        }
        Ok(Self { discs, file_ends, read, cancelled })
    }

    /// The size of disc `disc` in bytes, all its files together.
    fn disc_len(&self, disc: usize) -> u64 {
        self.file_ends
            .get(disc)
            .and_then(|ends| ends.last())
            .copied()
            .unwrap_or(0)
    }

    /// Every disc, the largest first: the order to start them in.
    fn largest_first(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.discs.len()).collect();
        order.sort_by_key(|&disc| std::cmp::Reverse(self.disc_len(disc)));
        order
    }

    /// Sorts `discs`, each with its index in the inputs, by name, the order
    /// of the table of contents. Names are unique, so the order is the same
    /// whichever sort does it.
    fn sort_by_name<T>(&self, discs: &mut [(usize, T)]) {
        discs.sort_unstable_by_key(|&(disc, _)| {
            self.discs
                .get(disc)
                .map(|input| input.sheet.source_filename.as_str())
        });
    }

    fn name(&self, disc: usize) -> String {
        self.discs.get(disc).map_or_else(String::new, |input| {
            input.sheet.source_filename.clone()
        })
    }

    /// Fills `buf` with disc `disc`'s bytes from `offset`, reading across
    /// its files where it must.
    fn read_disc(
        &self,
        disc: usize,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<(), SpriteShrinkCDError> {
        let ends = self.file_ends.get(disc).ok_or_else(|| {
            CompressError::Internal(format!("no disc {disc}"))
        })?;
        let mut position = offset;
        let mut rest = buf;
        while !rest.is_empty() {
            // The first file that ends after the position holds it. An empty
            // file ends where the one before it does, so it's never picked.
            let file = ends.iter().position(|&end| position < end).ok_or_else(
                || {
                    CompressError::Internal(format!(
                        "a read at {position} is past the end of disc {disc}"
                    ))
                },
            )?;
            let start = file
                .checked_sub(1)
                .and_then(|before| ends.get(before))
                .copied()
                .unwrap_or(0);
            let end = ends.get(file).copied().unwrap_or(start);
            let in_file = usize::try_from(end - position)
                .unwrap_or(usize::MAX)
                .min(rest.len());
            let (now, after) = rest.split_at_mut(in_file);
            (self.read)(disc, file, position - start, now)
                .map_err(callback_error)?;
            position += in_file as u64;
            rest = after;
        }
        Ok(())
    }

    /// Classifies disc `disc`'s sectors, reading it once from start to end,
    /// and returns what it found. Subheaders and exceptions are registered
    /// in `registries`, numbered as they're met. `stop` is set when another
    /// disc has failed.
    fn analyse_disc(
        &self,
        disc: usize,
        registries: (&SubheaderRegistry, &ExceptionRegistry),
        stop: &AtomicBool,
        progress: &(dyn Fn(u64) + Sync),
    ) -> Result<DiscAnalysis, SpriteShrinkCDError> {
        let (files, mut mapper) = self.mapper(disc, registries)?;
        let mut reader = DiscReader::new(self, disc, stop, progress);
        let mut hashing = HashingSectorReader::new(&mut reader);
        let classified = (0..mapper.sector_count()).try_for_each(|sector| {
            mapper.classify_next(&hashing.read_sector(sector)?);
            Ok(())
        });
        /*Classification read every sector, so this is the whole disc's hash.
        Verification and extraction check the rebuilt disc against it.*/
        let integrity_hash = hashing.finish();
        reader.error_or(classified)?;
        reader.finish_pass();
        Ok(DiscAnalysis::new(disc, files, mapper.finish(), integrity_hash))
    }

    /// The files of disc `disc` for its manifest, and a classifier for its
    /// sectors that registers what it finds in `registries`.
    fn mapper<'a>(
        &self,
        disc: usize,
        registries: (&'a SubheaderRegistry, &'a ExceptionRegistry),
    ) -> Result<(Vec<DiscFile>, DiscMapper<'a>), SpriteShrinkCDError> {
        let input = self.discs.get(disc).ok_or_else(|| {
            CompressError::Internal(format!("no disc {disc}"))
        })?;
        let sector_counts = sector_counts(input)?;
        let files = disc_files(&input.sheet, &sector_counts)?;
        let mapper = DiscMapper::new(
            &input.sheet,
            &sector_counts,
            registries.0,
            registries.1,
        )?;
        Ok((files, mapper))
    }
}

impl<H, R, C, E> Shared<H, R, C>
where
    H: Hashable,
    R: Fn(usize, usize, u64, &mut [u8]) -> Result<(), E>,
    C: Fn() -> bool,
    E: Error + IsCancelled + Send + Sync + 'static,
{
    /// Empty stores, kept as `storage` says.
    fn new(inputs: Arc<Inputs<R, C>>, storage: ChunkStorage) -> Self {
        Self { inputs, data: Store::new(storage), audio: Store::new(storage) }
    }

    /// Reads the bytes at `chunks`' locations back from their discs,
    /// checks each still has its hash, and calls `visit` with each one's
    /// bytes, in order. Chunks whose sectors lie next to each other on a
    /// disc are read in one call, up to [`MAX_MERGED_READ`] bytes of
    /// sectors, whichever runs of sectors they were cut from; chunks laid
    /// out in first-use order mostly do.
    fn read_back(
        &self,
        chunks: &[(H, Location)],
        mut visit: impl FnMut(&[u8]),
    ) -> Result<(), SpriteShrinkCDError> {
        let mut raw = Vec::new();
        let mut payload = Vec::new();
        let mut rest = chunks;
        while let Some(&(_, first)) = rest.first() {
            let (start, mut end) = first.sectors()?;
            let mut count = 1;
            for &(_, next) in rest.iter().skip(1) {
                let (next_start, next_end) = next.sectors()?;
                /*The next chunk starts in the last sector read, which it
                shares with the chunk before it, or in the sector after.*/
                if next.disc != first.disc
                    || !(end..=end + 1).contains(&next_start)
                    || (next_end + 1 - start) * SECTOR_BYTES > MAX_MERGED_READ
                {
                    break;
                }
                end = next_end;
                count += 1;
            }
            let (group, after) = rest.split_at(count);
            rest = after;

            /*A group is at most MAX_MERGED_READ bytes, or the sectors of one
            chunk of at most 16 MiB.*/
            raw.resize(in_memory((end - start + 1) * SECTOR_BYTES)?, 0);
            self.inputs.read_disc(
                first.disc,
                start * SECTOR_BYTES,
                &mut raw,
            )?;

            for &(hash, location) in group {
                let (chunk_start, chunk_end) = location.sectors()?;
                let sectors = raw
                    .get(
                        in_memory((chunk_start - start) * SECTOR_BYTES)?
                            ..in_memory(
                                (chunk_end - start + 1) * SECTOR_BYTES,
                            )?,
                    )
                    .ok_or_else(|| {
                        CompressError::Internal(
                            "a merged read is shorter than its chunks"
                                .to_string(),
                        )
                    })?;
                let skip = in_memory(location.offset % location.per_sector())?;
                let wanted = skip..skip + location.length as usize;
                /*Audio blocks hold every byte of their sectors, so they're
                taken from the read as they are.*/
                let bytes = if location.payload == WHOLE_SECTOR {
                    sectors.get(wanted)
                } else {
                    let range = location.payload();
                    payload.clear();
                    for sector in sectors.as_chunks::<SECTOR_LEN>().0 {
                        payload.extend_from_slice(
                            sector.get(range.clone()).unwrap_or_default(),
                        );
                    }
                    payload.get(wanted)
                };
                let bytes = bytes.ok_or_else(|| {
                    CompressError::Internal(
                        "a chunk's sectors are shorter than the chunk"
                            .to_string(),
                    )
                })?;
                if H::from_bytes_with_seed(bytes) != hash {
                    return Err(CompressError::InputChanged(
                        self.inputs.name(location.disc),
                    )
                    .into());
                }
                visit(bytes);
            }
        }
        Ok(())
    }

    /// The bytes of each chunk or block in `hashes`, in order.
    fn get(
        &self,
        kind: Kind,
        hashes: &[H],
    ) -> Result<Vec<Vec<u8>>, SpriteShrinkCDError> {
        if (self.inputs.cancelled)() {
            return Err(cancelled());
        }
        let store = match kind {
            Kind::Data => &self.data,
            Kind::Audio => &self.audio,
        };
        let missing = |hash: H| -> SpriteShrinkCDError {
            CompressError::Internal(format!(
                "{kind:?} chunk {hash:?} is missing from the store"
            ))
            .into()
        };
        match store {
            Store::Memory(map) => hashes
                .iter()
                .map(|&hash| {
                    map.get(&hash)
                        .map(|chunk| chunk.clone())
                        .ok_or_else(|| missing(hash))
                })
                .collect(),
            Store::Source(map) => {
                let located = hashes
                    .iter()
                    .map(|&hash| {
                        let location = map
                            .get(&hash)
                            .map(|location| *location)
                            .ok_or_else(|| missing(hash))?;
                        Ok((hash, location))
                    })
                    .collect::<Result<Vec<_>, SpriteShrinkCDError>>()?;
                let mut chunks = Vec::with_capacity(hashes.len());
                self.read_back(&located, |bytes| chunks.push(bytes.to_vec()))?;
                Ok(chunks)
            }
        }
    }

    /// Cuts up the disc `analysis` describes again, reading it once from
    /// start to end, and adds its chunks and blocks to the stores. `stop` is
    /// set when another disc has failed.
    fn chunk_disc(
        &self,
        analysis: &DiscAnalysis,
        sizes: ChunkerSizes,
        stop: &AtomicBool,
        progress: &(dyn Fn(u64) + Sync),
    ) -> Result<DiscCuts<H>, SpriteShrinkCDError> {
        let disc = analysis.disc;
        let runs = &analysis.rle_sector_map.runs;
        let mut types = runs.iter().flat_map(|&(length, sector_type)| {
            iter::repeat_n(sector_type, length as usize)
        });
        let mut reader = DiscReader::new(&self.inputs, disc, stop, progress);
        let mut sectors = TypedSectors::new(
            &mut reader,
            runs.iter().map(|&(length, _)| length).sum(),
            |_| types.next().unwrap_or(SectorType::None),
        );
        let cuts = self.cut_disc(&mut sectors, disc, sizes);
        let cuts = reader.error_or(cuts)?;
        reader.finish_pass();
        Ok(cuts)
    }

    /// Classifies disc `disc`'s sectors and cuts it up in one read of it,
    /// from start to end: [`Inputs::analyse_disc`] and
    /// [`Shared::chunk_disc`] together, with the arguments of both.
    fn analyse_and_chunk_disc(
        &self,
        disc: usize,
        registries: (&SubheaderRegistry, &ExceptionRegistry),
        sizes: ChunkerSizes,
        stop: &AtomicBool,
        progress: &(dyn Fn(u64) + Sync),
    ) -> Result<(DiscAnalysis, DiscCuts<H>), SpriteShrinkCDError> {
        let (files, mut mapper) = self.inputs.mapper(disc, registries)?;
        let mut reader = DiscReader::new(&self.inputs, disc, stop, progress);
        let mut hashing = HashingSectorReader::new(&mut reader);
        let mut sectors =
            TypedSectors::new(&mut hashing, mapper.sector_count(), |data| {
                mapper.classify_next(data)
            });
        let cuts = self.cut_disc(&mut sectors, disc, sizes);
        let integrity_hash = hashing.finish();
        let cuts = reader.error_or(cuts)?;
        reader.finish_pass();
        let analysis =
            DiscAnalysis::new(disc, files, mapper.finish(), integrity_hash);
        Ok((analysis, cuts))
    }

    /// Cuts disc `disc`'s data into chunks and its audio into blocks,
    /// taking every one of `sectors`, and adds them to the stores.
    fn cut_disc<P, F>(
        &self,
        sectors: &mut TypedSectors<'_, P, F>,
        disc: usize,
        sizes: ChunkerSizes,
    ) -> Result<DiscCuts<H>, SpriteShrinkCDError>
    where
        P: SectorDataProvider,
        F: FnMut(&[u8; SECTOR_LEN]) -> SectorType,
    {
        let mut cuts = DiscCuts {
            data_stream_layout: Vec::new(),
            audio_block_map: Vec::new(),
            new_data: 0,
            new_audio: 0,
        };
        let mut block =
            Vec::with_capacity(AUDIO_BLOCK_SECTORS as usize * SECTOR_LEN);
        /*Each turn takes at least the sector it loads. A run of audio longer
        than a block takes several turns.*/
        while let Some((start, sector_type)) = sectors.load()? {
            let run = SectorRun { disc, start, sector_type };
            if let Some(range) = sector_type.user_data_range() {
                self.chunk_data_run(sectors, run, range, sizes, &mut cuts)?;
            } else if matches!(
                sector_type,
                SectorType::Audio
                    | SectorType::PregapAudio
                    | SectorType::ZeroedAudio
            ) {
                self.cut_audio_block(sectors, run, &mut block, &mut cuts)?;
            } else {
                sectors.take();
            }
        }
        Ok(cuts)
    }

    /// Cuts one run of data sectors into chunks of its user data, the bytes
    /// `range` of each sector, adding them to the data store and to `cuts`.
    fn chunk_data_run<P, F>(
        &self,
        sectors: &mut TypedSectors<'_, P, F>,
        run: SectorRun,
        range: Range<usize>,
        sizes: ChunkerSizes,
        cuts: &mut DiscCuts<H>,
    ) -> Result<(), SpriteShrinkCDError>
    where
        P: SectorDataProvider,
        F: FnMut(&[u8; SECTOR_LEN]) -> SectorType,
    {
        let payload = (
            u16::try_from(range.start).unwrap_or(u16::MAX),
            u16::try_from(range.end).unwrap_or(u16::MAX),
        );
        let user_data = RunUserData {
            sectors,
            sector_type: run.sector_type,
            position: range.start,
            range,
        };
        let chunker = StreamCDC::with_level_and_seed(
            user_data,
            sizes.min,
            sizes.avg,
            sizes.max,
            Normalization::Level0,
            SS_SEED,
        );
        for chunk in chunker {
            if (self.inputs.cancelled)() {
                return Err(cancelled());
            }
            let chunk = chunk.map_err(io::Error::from)?;
            /*A chunk is at most four times the largest window, 16 MiB.*/
            let length = u32::try_from(chunk.length).map_err(|error| {
                CompressError::Internal(format!(
                    "a {}-byte chunk is longer than any window allows: {error}",
                    chunk.length
                ))
            })?;
            let hash = H::from_bytes_with_seed(&chunk.data);
            let location = Location {
                disc: run.disc,
                first_sector: run.start,
                offset: chunk.offset,
                length,
                payload,
            };
            if self.data.insert(hash, || chunk.data, location) {
                cuts.new_data += u64::from(length);
            }
            cuts.data_stream_layout
                .push(DataChunkLayout { hash, uncomp_len: length });
        }
        Ok(())
    }

    /// Cuts the next block, of up to [`AUDIO_BLOCK_SECTORS`] sectors, from a
    /// run of audio sectors, where `run` starts at the block. Adds it to the
    /// audio store and to `cuts`. `block` is a buffer to reuse.
    fn cut_audio_block<P, F>(
        &self,
        sectors: &mut TypedSectors<'_, P, F>,
        run: SectorRun,
        block: &mut Vec<u8>,
        cuts: &mut DiscCuts<H>,
    ) -> Result<(), SpriteShrinkCDError>
    where
        P: SectorDataProvider,
        F: FnMut(&[u8; SECTOR_LEN]) -> SectorType,
    {
        if (self.inputs.cancelled)() {
            return Err(cancelled());
        }
        block.clear();
        let mut sector_count = 0;
        while sector_count < AUDIO_BLOCK_SECTORS
            && sectors.load_if(run.sector_type)?
        {
            block.extend_from_slice(sectors.take());
            sector_count += 1;
        }

        let hash = H::from_bytes_with_seed(block);
        /*An audio block's region is the whole disc, every byte of each
        sector, so blocks next to each other are read back together.*/
        let length = u32::try_from(block.len()).map_err(|error| {
            CompressError::Internal(format!(
                "an audio block is too long: {error}"
            ))
        })?;
        let location = Location {
            disc: run.disc,
            first_sector: 0,
            offset: u64::from(run.start) * SECTOR_BYTES,
            length,
            payload: WHOLE_SECTOR,
        };
        if self.audio.insert(hash, || block.clone(), location) {
            cuts.new_audio += u64::from(length);
        }
        cuts.audio_block_map.push(ContentBlock {
            start_sector: run.start,
            sector_count,
            content_hash: hash,
            sector_type: run.sector_type,
        });
        Ok(())
    }
}

/// Whether the compressor can train a dictionary of `size` bytes: at most
/// [`MAX_DICTIONARY_SIZE`], and small enough to address in memory, which on
/// a 32-bit target `MAX_DICTIONARY_SIZE` itself isn't. `ArchiveBuilder`
/// checks both too, but only after the audio is compressed.
pub(crate) fn dictionary_size_fits(size: u64) -> bool {
    size <= MAX_DICTIONARY_SIZE && usize::try_from(size).is_ok()
}

/// The number of sectors in each of `input`'s files.
pub(crate) fn sector_counts(
    input: &DiscInput,
) -> Result<Vec<u32>, SpriteShrinkCDError> {
    let files = &input.sheet.files;
    if input.file_sizes.len() != files.len() {
        return Err(CompressError::FileCountMismatch {
            disc: input.sheet.source_filename.clone(),
            sizes: input.file_sizes.len(),
            files: files.len(),
        }
        .into());
    }
    file_sector_counts(
        files
            .iter()
            .map(|file| file.name.as_str())
            .zip(input.file_sizes.iter().copied()),
    )
}

/// A disc's bytes through the host's read callback, for one pass over it:
/// classifying it, cutting it up, or both.
///
/// Reads the host in pieces of [`DISC_READ_SIZE`] bytes and serves the
/// sector reads above it from them. Keeps the callback's error, which `Read`
/// can only report as an `io::Error`.
///
/// The pass adds exactly the disc's length to its progress callback: bytes
/// read twice aren't counted again, and bytes it skips are added when it
/// ends.
struct DiscReader<'a, R, C> {
    inputs: &'a Inputs<R, C>,
    disc: usize,
    len: u64,
    position: u64,
    buf: Vec<u8>,
    /// Where `buf` starts in the disc.
    buf_start: u64,
    stop: &'a AtomicBool,
    error: Option<SpriteShrinkCDError>,
    report: &'a (dyn Fn(u64) + Sync),
    /// Bytes this pass has counted, at most `len`.
    counted: u64,
    unreported: u64,
}

impl<'a, R, C, E> DiscReader<'a, R, C>
where
    R: Fn(usize, usize, u64, &mut [u8]) -> Result<(), E>,
    C: Fn() -> bool,
    E: Error + IsCancelled + Send + Sync + 'static,
{
    fn new(
        inputs: &'a Inputs<R, C>,
        disc: usize,
        stop: &'a AtomicBool,
        report: &'a (dyn Fn(u64) + Sync),
    ) -> Self {
        Self {
            inputs,
            disc,
            len: inputs.disc_len(disc),
            position: 0,
            buf: Vec::new(),
            buf_start: 0,
            stop,
            error: None,
            report,
            counted: 0,
            unreported: 0,
        }
    }

    /// Ends the pass in progress, adding what it skipped.
    fn finish_pass(&mut self) {
        let skipped = self.len.saturating_sub(self.counted);
        self.counted = self.len;
        let left = self.unreported + skipped;
        self.unreported = 0;
        if left > 0 {
            (self.report)(left);
        }
    }

    /// The reader's own error in place of `result`'s, if it kept one: the
    /// error a read failed with, which the analysis saw only as an
    /// `io::Error`.
    fn error_or<T>(
        &mut self,
        result: Result<T, SpriteShrinkCDError>,
    ) -> Result<T, SpriteShrinkCDError> {
        match (result, self.error.take()) {
            (Ok(value), None) => Ok(value),
            (_, Some(error)) | (Err(error), None) => Err(error),
        }
    }

    /// Reads the next piece of the disc from `position` into `buf`.
    fn fill(&mut self) -> io::Result<()> {
        if (self.inputs.cancelled)() || self.stop.load(Ordering::Relaxed) {
            self.error = Some(cancelled());
            return Err(io::Error::other("the run was stopped"));
        }
        let length = usize::try_from(self.len - self.position)
            .unwrap_or(usize::MAX)
            .min(DISC_READ_SIZE);
        self.buf.resize(length, 0);
        self.buf_start = self.position;
        if let Err(error) =
            self.inputs.read_disc(self.disc, self.position, &mut self.buf)
        {
            self.buf.clear();
            self.error = Some(error);
            return Err(io::Error::other("the disc read callback failed"));
        }
        Ok(())
    }
}

impl<R, C, E> Read for DiscReader<'_, R, C>
where
    R: Fn(usize, usize, u64, &mut [u8]) -> Result<(), E>,
    C: Fn() -> bool,
    E: Error + IsCancelled + Send + Sync + 'static,
{
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.position >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let buf_end = self.buf_start + self.buf.len() as u64;
        if !(self.buf_start..buf_end).contains(&self.position) {
            self.fill()?;
        }
        let start = usize::try_from(self.position - self.buf_start)
            .unwrap_or(usize::MAX);
        let available = self.buf.get(start..).unwrap_or_default();
        let length = available.len().min(buf.len());
        let (Some(to), Some(from)) =
            (buf.get_mut(..length), available.get(..length))
        else {
            return Ok(0);
        };
        to.copy_from_slice(from);
        self.position += length as u64;

        let counted = (length as u64).min(self.len - self.counted);
        self.counted += counted;
        self.unreported += counted;
        if self.unreported >= PROGRESS_STEP {
            (self.report)(self.unreported);
            self.unreported = 0;
        }
        Ok(length)
    }
}

impl<R, C, E> SectorDataProvider for DiscReader<'_, R, C>
where
    R: Fn(usize, usize, u64, &mut [u8]) -> Result<(), E>,
    C: Fn() -> bool,
    E: Error + IsCancelled + Send + Sync + 'static,
{
    fn read_sector(
        &mut self,
        sector_index: u32,
    ) -> io::Result<[u8; SECTOR_LEN]> {
        let mut sector = [0; SECTOR_LEN];
        self.position = u64::from(sector_index) * SECTOR_BYTES;
        self.read_exact(&mut sector)?;
        Ok(sector)
    }
}

/// Reads a disc's sectors a block at a time, hashing each block with
/// XXH3-64 as it's read, so the disc is hashed and classified in one read
/// of it.
///
/// Every sector must be read once, in order, from the first. A sector asked
/// for out of order is an error, as the hash would otherwise be of the
/// wrong bytes.
struct HashingSectorReader<'a, S> {
    source: &'a mut S,
    hasher: Xxh3,
    block: Vec<u8>,
    used: usize,
    next_sector: u32,
}

impl<'a, S: Read> HashingSectorReader<'a, S> {
    /// Reads `source` from where it is, which should be the disc's start.
    fn new(source: &'a mut S) -> Self {
        Self {
            source,
            hasher: Xxh3::new(),
            block: Vec::with_capacity(READ_BLOCK_SECTORS * SECTOR_LEN),
            used: 0,
            next_sector: 0,
        }
    }

    /// The XXH3-64 of the sectors read.
    fn finish(self) -> u64 {
        self.hasher.finish()
    }
}

impl<S: Read> SectorDataProvider for HashingSectorReader<'_, S> {
    fn read_sector(
        &mut self,
        sector_index: u32,
    ) -> io::Result<[u8; SECTOR_LEN]> {
        if sector_index != self.next_sector {
            return Err(io::Error::other(format!(
                "sector {sector_index} was read out of order, after sector {}",
                i64::from(self.next_sector) - 1
            )));
        }
        if self.used == self.block.len() {
            self.block.clear();
            self.used = 0;
            (&mut *self.source)
                .take((READ_BLOCK_SECTORS * SECTOR_LEN) as u64)
                .read_to_end(&mut self.block)?;
            self.hasher.update(&self.block);
        }
        // A block shorter than a sector means the disc ended early.
        let bytes = self
            .block
            .get(self.used..self.used + SECTOR_LEN)
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        let mut sector = [0u8; SECTOR_LEN];
        sector.copy_from_slice(bytes);
        self.used += SECTOR_LEN;
        self.next_sector += 1;
        Ok(sector)
    }
}

/// A disc's sectors in order, each with its type, one at a time.
///
/// A run of sectors ends where the type changes, which only shows once the
/// next sector is read and classified. So a sector is loaded first, and
/// stays loaded until it's taken: the run that finds a sector of another
/// type leaves it for the next run.
struct TypedSectors<'a, P, F> {
    provider: &'a mut P,
    /// The disc's length in sectors.
    count: u32,
    /// Gives a sector's type from its bytes. Called once for each sector, in
    /// order.
    type_of: F,
    /// The next sector to read.
    next: u32,
    /// The last sector read.
    sector: [u8; SECTOR_LEN],
    /// The index and type of `sector`, until it's taken.
    loaded: Option<(u32, SectorType)>,
}

impl<'a, P, F> TypedSectors<'a, P, F>
where
    P: SectorDataProvider,
    F: FnMut(&[u8; SECTOR_LEN]) -> SectorType,
{
    fn new(provider: &'a mut P, count: u32, type_of: F) -> Self {
        Self {
            provider,
            count,
            type_of,
            next: 0,
            sector: [0; SECTOR_LEN],
            loaded: None,
        }
    }

    /// The index and type of the loaded sector, reading the next one if the
    /// last was taken. `None` at the end of the disc.
    fn load(&mut self) -> io::Result<Option<(u32, SectorType)>> {
        if self.loaded.is_none() && self.next < self.count {
            self.sector = self.provider.read_sector(self.next)?;
            let sector_type = (self.type_of)(&self.sector);
            self.loaded = Some((self.next, sector_type));
            self.next += 1;
        }
        Ok(self.loaded)
    }

    /// Loads a sector as [`TypedSectors::load`] does, and returns whether
    /// there is one, of type `wanted`.
    fn load_if(&mut self, wanted: SectorType) -> io::Result<bool> {
        Ok(self.load()?.is_some_and(|(_, sector_type)| sector_type == wanted))
    }

    /// The bytes `range` of the loaded sector, which stays loaded.
    fn bytes(&self, range: Range<usize>) -> &[u8] {
        debug_assert!(self.loaded.is_some(), "no sector is loaded");
        self.sector.get(range).unwrap_or_default()
    }

    /// Takes the loaded sector, so the next load reads another.
    fn take(&mut self) -> &[u8; SECTOR_LEN] {
        debug_assert!(self.loaded.is_some(), "no sector is loaded");
        self.loaded = None;
        &self.sector
    }
}

/// The user data of one run of sectors, for the chunker. It ends before the
/// first sector of another type, which stays loaded.
struct RunUserData<'r, 'a, P, F> {
    sectors: &'r mut TypedSectors<'a, P, F>,
    sector_type: SectorType,
    /// The user data's bytes in each sector.
    range: Range<usize>,
    /// The next byte to give of the loaded sector, in `range`.
    position: usize,
}

impl<P, F> Read for RunUserData<'_, '_, P, F>
where
    P: SectorDataProvider,
    F: FnMut(&[u8; SECTOR_LEN]) -> SectorType,
{
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || !self.sectors.load_if(self.sector_type)? {
            return Ok(0);
        }
        let mut left = self.sectors.bytes(self.position..self.range.end);
        /*Reading from a slice copies what fits and can't fail.*/
        let length = left.read(buf)?;
        self.position += length;
        if self.position >= self.range.end {
            self.position = self.range.start;
            self.sectors.take();
        }
        Ok(length)
    }
}

/// Checks the discs' names, before anything is read: each must pass
/// [`check_entry_name`] as `<name>.bin`, no two may be the same ignoring
/// case, and a disc only extracted as its original files must have files
/// that can be written back.
pub(crate) fn check_disc_names(
    discs: &[DiscInput],
) -> Result<(), SpriteShrinkCDError> {
    let mut names = HashSet::with_capacity(discs.len());
    for disc in discs {
        let name = &disc.sheet.source_filename;
        check_entry_name(&format!("{name}.bin"))?;
        if !names.insert(name.to_lowercase()) {
            return Err(CompressError::DuplicateDiscName(name.clone()).into());
        }
        if disc.sheet.keeps_layout()
            && let Some(problem) = original_files_problem(&disc.sheet)
        {
            return Err(CompressError::UnusableFileNames {
                disc: name.clone(),
                problem,
            }
            .into());
        }
    }
    Ok(())
}

/// The chunker's sizes for `window_size`.
///
/// # Errors
///
/// `CompressError::InvalidWindowSize` for a window size outside
/// [`MIN_WINDOW_SIZE`] to [`MAX_WINDOW_SIZE`].
fn disc_chunker_sizes(
    window_size: u64,
) -> Result<ChunkerSizes, SpriteShrinkCDError> {
    let avg_size = u32::try_from(window_size)
        .ok()
        .filter(|_| (MIN_WINDOW_SIZE..=MAX_WINDOW_SIZE).contains(&window_size))
        .ok_or(CompressError::InvalidWindowSize(window_size))?;
    /*At most 4 MiB, so four times it still fits in a u32.*/
    Ok(ChunkerSizes { min: avg_size / 4, avg: avg_size, max: avg_size * 4 })
}

/// Discs read once to hash them and sort their sectors into audio, data
/// and exceptions, by [`analyse_discs`]. None of it depends on the window
/// size, so [`AnalysedDiscs::chunk`] can cut them up again for each window
/// size tried.
pub struct AnalysedDiscs<R, C> {
    inputs: Arc<Inputs<R, C>>,
    /// One per disc, sorted by name: the table of contents' order.
    discs: Vec<DiscAnalysis>,
    /// One entry per disc, sorted by name, without the `.bin` the archive
    /// adds.
    toc: Vec<SSMDTocEntry>,
    exception_index: Arc<[u64]>,
    exception_blob: Arc<[u8]>,
    subheader_table: Arc<[[u8; 8]]>,
}

impl<R, C> std::fmt::Debug for AnalysedDiscs<R, C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnalysedDiscs")
            .field("discs", &self.toc.len())
            .finish_non_exhaustive()
    }
}

/// Reads every disc once from start to end through `read`, hashing it and
/// sorting its sectors into audio, data and exceptions. Discs are handled
/// on up to `worker_threads` threads at once (`0` uses the available
/// parallelism).
///
/// The result doesn't depend on the window size: [`AnalysedDiscs::chunk`]
/// cuts the discs up, and can be called again for another window size
/// without classifying them again. For one window size, [`chunk_discs`]
/// does both in one read of each disc.
///
/// # Arguments
///
/// * `discs`: The discs, in any order; the archive lists them by name.
/// * `read`: Fills the buffer it's given with the bytes of file `file` of
///   disc `disc` (indexes into `discs` and its sheet's `FILE` lines)
///   starting at `offset`, all of them, or returns an error. Called from
///   several threads at once, so it must use positioned reads, not a shared
///   position. It's called again by [`AnalysedDiscs::chunk`], and in
///   [`ChunkStorage::Source`] mode until compression finishes. An error
///   whose `is_cancelled` is true stops the run as a cancellation.
/// * `cancelled`: Returns true to stop the run. Checked between reads,
///   until compression finishes.
/// * `progress`: Called with the bytes of each disc read, from several
///   threads at once.
///
/// # Errors
///
/// - `SpriteShrinkCDError::SpriteShrink` for a disc name that readers
///   would refuse.
/// - `SpriteShrinkCDError::Compress` for two discs with one name, or a
///   disc only extracted as its original files whose files can't be
///   written back.
/// - `SpriteShrinkCDError::Compress` or `SpriteShrinkCDError::Analysis`
///   for file sizes that don't fit the sheet, and
///   `SpriteShrinkCDError::Mapper` for a sheet that doesn't fit the files.
/// - `SpriteShrinkCDError::External` for an error from `read`.
/// - A cancellation if `cancelled` returns true, or `read` reports one.
pub fn analyse_discs<R, C, E, P>(
    discs: Vec<DiscInput>,
    read: R,
    cancelled: C,
    worker_threads: usize,
    progress: P,
) -> Result<AnalysedDiscs<R, C>, SpriteShrinkCDError>
where
    R: Fn(usize, usize, u64, &mut [u8]) -> Result<(), E>
        + Send
        + Sync
        + 'static,
    C: Fn() -> bool + Send + Sync + 'static,
    E: Error + IsCancelled + Send + Sync + 'static,
    P: Fn(u64) + Sync,
{
    let inputs = Inputs::new(discs, read, cancelled)?;
    let subheaders = SubheaderRegistry::default();
    let exceptions = ExceptionRegistry::default();
    let mut classified = run_jobs(
        &inputs.largest_first(),
        worker_count(worker_threads),
        |disc, stop| {
            inputs.analyse_disc(
                disc,
                (&subheaders, &exceptions),
                stop,
                &progress,
            )
        },
    )?;
    inputs.sort_by_name(&mut classified);
    let analyses = classified.into_iter().map(|(_, analysis)| analysis);
    AnalysedDiscs::new(
        Arc::new(inputs),
        analyses.collect(),
        &subheaders,
        &exceptions,
    )
}

/// What [`analyse_and_chunk_discs`] returns: the discs' analysis, and the
/// discs chunked.
pub type AnalysedAndChunked<H, R, C> =
    (AnalysedDiscs<R, C>, ChunkedDiscs<H, R, C>);

/// Does what [`analyse_discs`] and then [`AnalysedDiscs::chunk`] do, in one
/// read of each disc from start to end: for trying several window sizes,
/// the first of them `options.window_size`. The analysis chunks the discs
/// again for the others. For a single window size, use [`chunk_discs`].
///
/// # Arguments
///
/// * `discs`, `read`, `cancelled`: As for [`analyse_discs`].
/// * `options`: The window size, threads and storage.
/// * `progress`: Called with the bytes of each disc read, from several
///   threads at once.
///
/// # Errors
///
/// - `SpriteShrinkCDError::Compress` for a window size outside
///   [`MIN_WINDOW_SIZE`] to [`MAX_WINDOW_SIZE`], before any disc is read.
/// - Any error from [`analyse_discs`] or [`AnalysedDiscs::chunk`].
pub fn analyse_and_chunk_discs<H, R, C, E, P>(
    discs: Vec<DiscInput>,
    read: R,
    cancelled: C,
    options: ChunkOptions,
    progress: P,
) -> Result<AnalysedAndChunked<H, R, C>, SpriteShrinkCDError>
where
    H: Hashable,
    R: Fn(usize, usize, u64, &mut [u8]) -> Result<(), E>
        + Send
        + Sync
        + 'static,
    C: Fn() -> bool + Send + Sync + 'static,
    E: Error + IsCancelled + Send + Sync + 'static,
    P: Fn(u64) + Sync,
{
    let sizes = disc_chunker_sizes(options.window_size)?;
    let inputs = Arc::new(Inputs::new(discs, read, cancelled)?);
    let shared = Shared::new(Arc::clone(&inputs), options.storage);
    let subheaders = SubheaderRegistry::default();
    let exceptions = ExceptionRegistry::default();
    let mut discs = run_jobs(
        &inputs.largest_first(),
        worker_count(options.worker_threads),
        |disc, stop| {
            shared.analyse_and_chunk_disc(
                disc,
                (&subheaders, &exceptions),
                sizes,
                stop,
                &progress,
            )
        },
    )?;
    inputs.sort_by_name(&mut discs);
    let (discs, cuts) = discs.into_iter().map(|(_, disc)| disc).unzip();
    let analysed = AnalysedDiscs::new(inputs, discs, &subheaders, &exceptions)?;
    let chunked = analysed.with_cuts(shared, cuts);
    Ok((analysed, chunked))
}

impl<R, C, E> AnalysedDiscs<R, C>
where
    R: Fn(usize, usize, u64, &mut [u8]) -> Result<(), E>
        + Send
        + Sync
        + 'static,
    C: Fn() -> bool + Send + Sync + 'static,
    E: Error + IsCancelled + Send + Sync + 'static,
{
    /// Puts together `discs`, sorted by name, whose subheaders and
    /// exceptions are in the two registries.
    fn new(
        inputs: Arc<Inputs<R, C>>,
        mut discs: Vec<DiscAnalysis>,
        subheaders: &SubheaderRegistry,
        exceptions: &ExceptionRegistry,
    ) -> Result<Self, SpriteShrinkCDError> {
        // The discs registered subheaders and exceptions in thread order.
        // Sorting both tables and renumbering every disc against them makes
        // the archive the same on every run.
        let subheader_table = subheaders.sorted_table()?;
        let exception_table = exceptions.sorted_table()?;

        let mut toc = Vec::with_capacity(discs.len());
        for analysis in &mut discs {
            subheader_table.renumber(&mut analysis.subheader_index)?;
            exception_table.renumber(&mut analysis.exception_index)?;
            let sector_count: u64 = analysis
                .rle_sector_map
                .runs
                .iter()
                .map(|&(run, _)| u64::from(run))
                .sum();
            toc.push(SSMDTocEntry {
                filename: inputs.name(analysis.disc),
                collection_id: inputs
                    .discs
                    .get(analysis.disc)
                    .map_or(crate::NO_COLLECTION, |input| input.collection_id),
                uncompressed_size: sector_count * SECTOR_BYTES,
            });
        }

        Ok(Self {
            inputs,
            discs,
            toc,
            exception_index: exception_table.index.into(),
            exception_blob: exception_table.blob.into(),
            subheader_table: subheader_table.entries.into(),
        })
    }

    /// The discs chunked into `shared`'s stores, `cuts` holding what each
    /// was cut into, in the order of `self.discs`.
    ///
    /// The analysis stays for the next chunking, so the result shares its
    /// exception and subheader tables, and copies the rest: one manifest and
    /// one table of contents entry per disc.
    fn with_cuts<H: Hashable>(
        &self,
        shared: Shared<H, R, C>,
        cuts: Vec<DiscCuts<H>>,
    ) -> ChunkedDiscs<H, R, C> {
        let mut data_size = 0;
        let mut audio_size = 0;
        let mut manifests = Vec::with_capacity(cuts.len());
        for (analysis, cuts) in self.discs.iter().zip(cuts) {
            data_size += cuts.new_data;
            audio_size += cuts.new_audio;
            manifests.push(DiscManifest {
                files: analysis.files.clone(),
                lba_map: analysis.lba_map.clone(),
                rle_sector_map: analysis.rle_sector_map.clone(),
                audio_block_map: cuts.audio_block_map,
                data_stream_layout: cuts.data_stream_layout,
                subheader_index: analysis.subheader_index.clone(),
                disc_exception_index: analysis.exception_index.clone(),
                integrity_hash: analysis.integrity_hash,
            });
        }
        /*Ordered once, for every trial and for compressing.*/
        let data_order = ssmd_data_order(&manifests);
        ChunkedDiscs {
            shared: Arc::new(shared),
            toc: self.toc.clone(),
            manifests,
            exception_index: Arc::clone(&self.exception_index),
            exception_blob: Arc::clone(&self.exception_blob),
            subheader_table: Arc::clone(&self.subheader_table),
            audio_size,
            estimator: SizeEstimator::new(data_order, data_size),
            metadata_len: OnceLock::new(),
        }
    }

    /// Cuts the discs' data into content-defined chunks and their audio
    /// into blocks, and keeps each unique chunk and block until it's
    /// compressed, reading each disc once more from start to end. Discs are
    /// handled on up to `options.worker_threads` threads at once.
    ///
    /// Borrows the analysis, so it can be called again for another window
    /// size; each result has its own chunks and shares the analysis's
    /// exception and subheader tables. `progress` is called with the
    /// bytes of each disc read, from several threads at once.
    ///
    /// # Errors
    ///
    /// - `SpriteShrinkCDError::Compress` for a window size outside
    ///   [`MIN_WINDOW_SIZE`] to [`MAX_WINDOW_SIZE`].
    /// - `SpriteShrinkCDError::External` for an error from `read`.
    /// - A cancellation if `cancelled` returns true, or `read` reports one.
    pub fn chunk<H, P>(
        &self,
        options: ChunkOptions,
        progress: P,
    ) -> Result<ChunkedDiscs<H, R, C>, SpriteShrinkCDError>
    where
        H: Hashable,
        P: Fn(u64) + Sync,
    {
        let sizes = disc_chunker_sizes(options.window_size)?;
        let shared = Shared::new(Arc::clone(&self.inputs), options.storage);

        /*The largest discs start first. Indexes are into `self.discs`, in
        table of contents order.*/
        let mut order: Vec<usize> = (0..self.discs.len()).collect();
        order.sort_by_key(|&index| {
            std::cmp::Reverse(
                self.discs
                    .get(index)
                    .map_or(0, |analysis| self.inputs.disc_len(analysis.disc)),
            )
        });
        let mut chunked = run_jobs(
            &order,
            worker_count(options.worker_threads),
            |index, stop| {
                let analysis = self.discs.get(index).ok_or_else(|| {
                    CompressError::Internal(format!("no analysis {index}"))
                })?;
                shared.chunk_disc(analysis, sizes, stop, &progress)
            },
        )?;
        chunked.sort_unstable_by_key(|&(index, _)| index);
        let cuts = chunked.into_iter().map(|(_, cuts)| cuts).collect();
        Ok(self.with_cuts(shared, cuts))
    }
}

/// Sorts every disc's sectors into audio, data and exceptions, cuts the
/// data into content-defined chunks and the audio into blocks, and keeps
/// each unique chunk and block until it's compressed.
///
/// Each disc is read once through `read`, from start to end. Discs are
/// handled on up to `options.worker_threads` threads at once. To try
/// several window sizes, use [`analyse_and_chunk_discs`], which also gives
/// the analysis that [`AnalysedDiscs::chunk`] needs for the others.
///
/// # Arguments
///
/// * `discs`, `read`, `cancelled`: As for [`analyse_discs`].
/// * `options`: The window size, threads and storage.
/// * `progress`: Called with the bytes of each disc read, from several
///   threads at once.
///
/// # Errors
///
/// - `SpriteShrinkCDError::Compress` for a window size outside
///   [`MIN_WINDOW_SIZE`] to [`MAX_WINDOW_SIZE`], before any disc is read.
/// - Any error from [`analyse_discs`] or [`AnalysedDiscs::chunk`].
pub fn chunk_discs<H, R, C, E, P>(
    discs: Vec<DiscInput>,
    read: R,
    cancelled: C,
    options: ChunkOptions,
    progress: P,
) -> Result<ChunkedDiscs<H, R, C>, SpriteShrinkCDError>
where
    H: Hashable,
    R: Fn(usize, usize, u64, &mut [u8]) -> Result<(), E>
        + Send
        + Sync
        + 'static,
    C: Fn() -> bool + Send + Sync + 'static,
    E: Error + IsCancelled + Send + Sync + 'static,
    P: Fn(u64) + Sync,
{
    let (_, chunked) =
        analyse_and_chunk_discs(discs, read, cancelled, options, progress)?;
    Ok(chunked)
}

impl<H, R, C, E> ChunkedDiscs<H, R, C>
where
    H: Hashable,
    R: Fn(usize, usize, u64, &mut [u8]) -> Result<(), E>
        + Send
        + Sync
        + 'static,
    C: Fn() -> bool + Send + Sync + 'static,
    E: Error + IsCancelled + Send + Sync + 'static,
{
    /// The total size in bytes of the unique data chunks and audio blocks.
    #[must_use]
    pub fn unique_size(&self) -> u64 {
        self.estimator.total_data_size() + self.audio_size
    }

    /// The table of contents, sorted by disc name. The archive's names add
    /// `.bin`.
    #[must_use]
    pub fn toc(&self) -> &[SSMDTocEntry] {
        &self.toc
    }

    /// A fetch callback reading `kind` from the store, which owns what it
    /// uses.
    fn fetcher(
        shared: Arc<Shared<H, R, C>>,
        kind: Kind,
    ) -> impl Fn(&[H]) -> Result<Vec<Vec<u8>>, SpriteShrinkCDError>
    + Send
    + Sync
    + 'static {
        move |hashes: &[H]| shared.get(kind, hashes)
    }

    /// A fetch callback for a compressor, reading `kind` from the store,
    /// whose errors are kept in `kept`.
    fn compressor_fetcher(
        shared: Arc<Shared<H, R, C>>,
        kind: Kind,
        kept: &Arc<StoreError>,
    ) -> impl Fn(&[H]) -> Result<Vec<Vec<u8>>, SpriteShrinkError>
    + Send
    + Sync
    + 'static {
        let kept = Arc::clone(kept);
        move |hashes: &[H]| {
            shared.get(kind, hashes).map_err(|error| kept.keep(error))
        }
    }

    /// Estimates the archive's size with a dictionary of up to
    /// `dictionary_size` bytes, for choosing a window size (chunking again
    /// for each) or a dictionary size. Leaves out the audio, its compressed
    /// blocks and their index, which depend on neither size.
    ///
    /// The data chunks are estimated as
    /// [`SizeEstimator::estimate`](sprite_shrink::SizeEstimator::estimate)
    /// does, at `compression_level` capped at 7 on `worker_threads` threads
    /// (`0` uses the available parallelism), and the rest of the prefix is
    /// added. The training sample is kept until [`ChunkedDiscs::compress`],
    /// and reused by trials whose dictionary sizes take the same one.
    ///
    /// # Errors
    ///
    /// - `SpriteShrinkCDError::Compress` if `dictionary_size` is more than
    ///   [`MAX_DICTIONARY_SIZE`], or, in [`ChunkStorage::Source`] mode, if
    ///   a disc's files changed since they were chunked.
    /// - `SpriteShrinkCDError::External` for an error from `read`.
    /// - A cancellation if `cancelled` returns true.
    /// - `SpriteShrinkCDError::SpriteShrink` if sampling or compressing
    ///   fails.
    pub fn test_compression(
        &self,
        compression_level: i32,
        dictionary_size: u64,
        worker_threads: usize,
    ) -> Result<u64, SpriteShrinkCDError> {
        if !dictionary_size_fits(dictionary_size) {
            return Err(
                CompressError::InvalidDictionarySize(dictionary_size).into()
            );
        }
        let kept = Arc::new(StoreError::default());
        let estimate = self
            .estimator
            .estimate(
                dictionary_size,
                compression_level,
                worker_threads,
                Self::compressor_fetcher(
                    Arc::clone(&self.shared),
                    Kind::Data,
                    &kept,
                ),
            )
            .map_err(|error| StoreError::restore(kept, error.into()))?;
        let metadata = *self.metadata_len.get_or_init(|| {
            /*The archive's names add `.bin`.*/
            let toc: Vec<SSMDTocEntry> = self
                .toc
                .iter()
                .map(|entry| SSMDTocEntry {
                    filename: format!("{}.bin", entry.filename),
                    ..entry.clone()
                })
                .collect();
            ssmd_metadata_len(
                &toc,
                &self.manifests,
                &self.exception_index,
                &self.subheader_table,
                &self.exception_blob,
            )
        });
        Ok(estimate.total() + metadata)
    }

    /// Rebuilds every disc from the stored chunks and blocks and checks it
    /// against the XXH3-64 taken while it was classified, which extraction
    /// checks too, on up to `worker_threads` threads (`0` uses the available
    /// parallelism). Each disc also has two threads fetching its chunks.
    /// Two different chunks with one hash would make a disc rebuild wrong,
    /// so this stops a collision from reaching the archive.
    ///
    /// `progress` is called with the bytes rebuilt, from several threads at
    /// once.
    ///
    /// # Errors
    ///
    /// - `SpriteShrinkCDError::Compress` naming a disc that doesn't rebuild,
    ///   with both hashes. [`SpriteShrinkCDError::is_integrity_mismatch`]
    ///   is true for it.
    /// - `SpriteShrinkCDError::Compress` in [`ChunkStorage::Source`] mode,
    ///   if a disc's files changed since they were chunked.
    /// - `SpriteShrinkCDError::External` for an error from the read callback.
    /// - A cancellation if the run was cancelled.
    /// - Any other error from rebuilding a disc.
    pub fn verify(
        &self,
        worker_threads: usize,
        progress: impl Fn(u64) + Sync,
    ) -> Result<(), SpriteShrinkCDError> {
        /*The largest discs start first.*/
        let mut order: Vec<usize> = (0..self.manifests.len()).collect();
        order.sort_by_key(|&disc| {
            std::cmp::Reverse(
                self.toc.get(disc).map_or(0, |entry| entry.uncompressed_size),
            )
        });
        /*The fetch threads can't see run_jobs' flag, so they stop at their
        own once any disc fails.*/
        let failed = Arc::new(AtomicBool::new(false));

        run_jobs(&order, worker_count(worker_threads), |disc, _stop| {
            let manifest = self.manifests.get(disc).ok_or_else(|| {
                CompressError::Internal(format!("no manifest {disc}"))
            })?;
            let stoppable = |kind| {
                let fetch = Self::fetcher(Arc::clone(&self.shared), kind);
                let failed = Arc::clone(&failed);
                move |hashes: &[H]| {
                    if failed.load(Ordering::Relaxed) {
                        return Err(cancelled());
                    }
                    fetch(hashes)
                }
            };
            let result = verify_disc_integrity(
                manifest,
                &self.exception_index,
                &self.exception_blob,
                &self.subheader_table,
                stoppable(Kind::Data),
                stoppable(Kind::Audio),
                &progress,
            );
            result.map_err(|error| {
                failed.store(true, Ordering::Relaxed);
                self.verify_error(disc, error)
            })
        })?;
        Ok(())
    }

    /// `error` from verifying disc `disc`, with the store's own errors
    /// unwrapped from the `External` the fetch threads put them in, and a
    /// hash mismatch naming the disc.
    fn verify_error(
        &self,
        disc: usize,
        error: SpriteShrinkCDError,
    ) -> SpriteShrinkCDError {
        match error {
            SpriteShrinkCDError::External(boxed) => {
                match boxed.downcast::<SpriteShrinkCDError>() {
                    Ok(store) => *store,
                    Err(other) => SpriteShrinkCDError::External(other),
                }
            }
            SpriteShrinkCDError::Reconstruction(
                ReconstructionError::HashMismatchError { orig_hash, calc_hash },
            ) => CompressError::DiscDoesNotRebuild {
                /*`disc` is a place in the table of contents, which is sorted
                by name, not in the order the discs were given.*/
                disc: self
                    .toc
                    .get(disc)
                    .map_or_else(String::new, |entry| entry.filename.clone()),
                stored: orig_hash,
                rebuilt: calc_hash,
            }
            .into(),
            other => other,
        }
    }

    /// Compresses every unique audio block with FLAC, trains the dictionary
    /// and compresses every unique data chunk, and returns the archive's
    /// prefix: every byte before the compressed audio and data, which are
    /// passed to `write` in order. The archive is the prefix followed by
    /// everything `write` was given.
    ///
    /// Each disc's chunks and blocks are stored in the order the disc uses
    /// them, so extracting a disc reads the archive mostly forward.
    ///
    /// # Errors
    ///
    /// - `SpriteShrinkCDError::Compress` if the dictionary size is more than
    ///   [`MAX_DICTIONARY_SIZE`], or than a 32-bit target can address,
    ///   before anything is compressed.
    /// - The compressors' errors; an error from `write` comes back with its
    ///   message only.
    /// - `SpriteShrinkCDError::Compress` in [`ChunkStorage::Source`] mode,
    ///   if a disc's files changed since they were chunked.
    /// - `SpriteShrinkCDError::External` for an error from the read callback.
    /// - A cancellation if the run was cancelled or `write` reports one.
    /// - [`build_ssmd_prefix`]'s errors.
    pub fn compress<W, WE, P>(
        self,
        options: CompressOptions,
        mut write: W,
        progress: P,
    ) -> Result<CompressedArchive, SpriteShrinkCDError>
    where
        W: FnMut(&[u8]) -> Result<(), WE>,
        WE: Error + IsCancelled + Send + Sync + 'static,
        P: Fn(SsmdProgress) + Send + Sync + 'static,
    {
        if !dictionary_size_fits(options.dictionary_size) {
            return Err(CompressError::InvalidDictionarySize(
                options.dictionary_size,
            )
            .into());
        }
        let Self {
            shared,
            mut toc,
            manifests,
            exception_index,
            exception_blob,
            subheader_table,
            estimator,
            metadata_len,
            ..
        } = self;
        /*A partly moved value drops its other fields only at the end of
        the function, so the metadata length is dropped here.*/
        drop(metadata_len);
        let data_size = estimator.total_data_size();
        /*Frees the trials' sample before compressing.*/
        let data_order = estimator.into_hashes();
        /*The compressors take one error type for reading and writing.*/
        let mut write_out = |bytes: &[u8]| {
            write(bytes).map_err(|error| {
                if error.is_cancelled() {
                    SpriteShrinkError::Cancelled
                } else {
                    SpriteShrinkError::External(Box::new(error))
                }
            })
        };

        let audio_order = ssmd_audio_order(&manifests);

        let mut audio_block_index: Vec<(H, ChunkLocation)> = Vec::new();
        let mut audio_blob_size = 0_u64;
        if !audio_order.is_empty() {
            progress(SsmdProgress::Audio {
                total_blocks: audio_order.len() as u64,
            });
            let kept = Arc::new(StoreError::default());
            let fetch = Self::compressor_fetcher(
                Arc::clone(&shared),
                Kind::Audio,
                &kept,
            );
            /*Called once per compressed block, in order, so it also counts
            the blocks done.*/
            let write_block = |block: &[u8]| -> Result<(), SpriteShrinkError> {
                write_out(block)?;
                audio_blob_size += block.len() as u64;
                progress(SsmdProgress::AudioBlockCompressed);
                Ok(())
            };
            audio_block_index = compress_audio_blocks(
                &audio_order,
                fetch,
                write_block,
                options.worker_threads,
            )
            .map_err(|error| StoreError::restore(kept, error))?;
        }
        //The audio is compressed, so its order isn't needed while the data is.
        drop(audio_order);

        /*The closure owns the last handle on the chunk store, so the store
        is freed when the build finishes, before the prefix is built.*/
        let kept = Arc::new(StoreError::default());
        let fetch = Self::compressor_fetcher(shared, Kind::Data, &kept);
        /*The hash list is moved in, so the builder frees it when the build
        finishes.*/
        let comp =
            ArchiveBuilder::new(data_order, data_size, fetch, &mut write_out)
                .compression_level(options.compression_level)
                .dictionary_size(options.dictionary_size)
                .dictionary_training(options.dictionary_training)
                .worker_threads(options.worker_threads)
                .progress(move |report| {
                    progress(SsmdProgress::Data(report));
                })
                .build()
                .map_err(|error| StoreError::restore(kept, error.into()))?;

        for entry in &mut toc {
            entry.filename.push_str(".bin");
        }
        let prefix = build_ssmd_prefix(&SSMDPrefix {
            toc: &toc,
            disc_manifests: &manifests,
            comp: &comp,
            audio_block_index: &audio_block_index,
            exception_index: &exception_index,
            subheader_table: &subheader_table,
            exception_blob: &exception_blob,
            audio_blob_size,
        })?;
        Ok(CompressedArchive { prefix, dictionary_size: comp.dictionary_size })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use sprite_shrink::DictionaryTraining;

    use super::*;
    use crate::reconstruction::rebuild_sector_bitwise;

    const DATA_SECTORS: u32 = 40;
    const AUDIO_SECTORS: u32 = 32;

    /// A Mode 1 track of `DATA_SECTORS` sectors, then an audio track of
    /// `AUDIO_SECTORS`, none of whose bytes repeat in a pattern.
    fn disc_image() -> Vec<u8> {
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut noise = |len: usize| -> Vec<u8> {
            (0..len)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    state.to_le_bytes()[0]
                })
                .collect()
        };
        let mut image = Vec::new();
        for sector in 0..DATA_SECTORS {
            // Real discs start at MSF 00:02:00, frame 150.
            let rebuilt = rebuild_sector_bitwise(
                &noise(2048),
                &[0; 8],
                SectorType::Mode1,
                150 + sector,
                None,
            )
            .unwrap();
            image.extend_from_slice(&rebuilt);
        }
        image.extend(noise(AUDIO_SECTORS as usize * SECTOR_LEN));
        image
    }

    fn disc(name: &str, size: u64) -> DiscInput {
        let cue = "FILE \"disc.bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n  \
                   TRACK 02 AUDIO\n    INDEX 01 00:00:40\n";
        DiscInput {
            sheet: parse_cue_sheet(name, cue).unwrap(),
            file_sizes: vec![size],
            collection_id: crate::NO_COLLECTION,
        }
    }

    /// A read callback, boxed so [`chunked_then_changed`] can name it.
    type BoxedRead = Box<
        dyn Fn(usize, usize, u64, &mut [u8]) -> Result<(), SpriteShrinkCDError>
            + Send
            + Sync,
    >;

    /// The disc chunked from source, which then reads back with the byte at
    /// `changed` flipped.
    fn chunked_then_changed(
        changed: usize,
    ) -> ChunkedDiscs<u64, BoxedRead, fn() -> bool> {
        let image = Arc::new(disc_image());
        let size = image.len() as u64;
        let flipped = Arc::new(AtomicBool::new(false));
        let read: BoxedRead = {
            let flipped = Arc::clone(&flipped);
            Box::new(move |_: usize, _: usize, offset: u64, buf: &mut [u8]| {
                let start = usize::try_from(offset).unwrap();
                buf.copy_from_slice(&image[start..start + buf.len()]);
                if flipped.load(Ordering::Relaxed)
                    && let Some(byte) = changed
                        .checked_sub(start)
                        .and_then(|at| buf.get_mut(at))
                {
                    *byte ^= 1;
                }
                Ok(())
            })
        };
        let chunked = chunk_discs::<u64, _, _, _, _>(
            vec![disc("disc", size)],
            read,
            (|| false) as fn() -> bool,
            ChunkOptions {
                window_size: 1024,
                worker_threads: 2,
                storage: ChunkStorage::Source,
            },
            |_| {},
        )
        .unwrap();
        flipped.store(true, Ordering::Relaxed);
        chunked
    }

    fn assert_input_changed(error: &SpriteShrinkCDError) {
        assert!(
            matches!(
                error,
                SpriteShrinkCDError::Compress(CompressError::InputChanged(name)) if name == "disc"
            ),
            "{error:?}"
        );
    }

    /// The test disc analysed from memory.
    fn analysed() -> AnalysedDiscs<BoxedRead, fn() -> bool> {
        let image = disc_image();
        let size = image.len() as u64;
        let read: BoxedRead =
            Box::new(move |_: usize, _: usize, offset: u64, buf: &mut [u8]| {
                let start = usize::try_from(offset).unwrap();
                buf.copy_from_slice(&image[start..start + buf.len()]);
                Ok(())
            });
        analyse_discs(
            vec![disc("disc", size)],
            read,
            (|| false) as fn() -> bool,
            2,
            |_| {},
        )
        .unwrap()
    }

    fn chunk_options(window_size: u64) -> ChunkOptions {
        ChunkOptions {
            window_size,
            worker_threads: 2,
            storage: ChunkStorage::Memory,
        }
    }

    fn compress_options() -> CompressOptions {
        CompressOptions {
            compression_level: 3,
            dictionary_size: 4096,
            dictionary_training: DictionaryTraining::Fast,
            worker_threads: 2,
        }
    }

    /// The archive `chunked` compresses to, prefix and then the rest.
    fn archive_of(
        chunked: ChunkedDiscs<u64, BoxedRead, fn() -> bool>,
    ) -> Vec<u8> {
        let mut body = Vec::new();
        let write = |bytes: &[u8]| {
            body.extend_from_slice(bytes);
            Ok::<_, SpriteShrinkCDError>(())
        };
        let mut archive =
            chunked.compress(compress_options(), write, |_| {}).unwrap().prefix;
        archive.extend_from_slice(&body);
        archive
    }

    /*Chunking keeps nothing of an earlier chunking of the same analysis.*/
    #[test]
    #[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
    fn chunking_one_analysis_again_gives_the_same_archive() {
        let analysed = analysed();
        drop(analysed.chunk::<u64, _>(chunk_options(4096), |_| {}).unwrap());
        let again =
            archive_of(analysed.chunk(chunk_options(1024), |_| {}).unwrap());

        let image = disc_image();
        let size = image.len() as u64;
        let read: BoxedRead =
            Box::new(move |_: usize, _: usize, offset: u64, buf: &mut [u8]| {
                let start = usize::try_from(offset).unwrap();
                buf.copy_from_slice(&image[start..start + buf.len()]);
                Ok(())
            });
        let once = archive_of(
            chunk_discs(
                vec![disc("disc", size)],
                read,
                (|| false) as fn() -> bool,
                chunk_options(1024),
                |_| {},
            )
            .unwrap(),
        );
        assert!(once == again, "the archives differ");
    }

    /*At a level the estimate doesn't cap, with the sample it takes, it
    trains the same dictionary as compressing does, so it should come to
    the archive's size without the audio and its index exactly.*/
    #[test]
    #[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
    fn the_estimate_is_the_archive_size_without_the_audio() {
        let chunked =
            analysed().chunk::<u64, _>(chunk_options(512), |_| {}).unwrap();
        let estimate = chunked.test_compression(3, 4096, 2).unwrap();

        let archive = archive_of(chunked);
        let header_len = sprite_shrink::FileHeader::HEADER_SIZE as usize;
        let header =
            sprite_shrink::parse_file_header(&archive[..header_len]).unwrap();
        let start = usize::try_from(header.format_data_offset).unwrap();
        let format_len =
            usize::try_from(crate::lib_structs::SSMDFormatData::SIZE).unwrap();
        let format = crate::decode::parse_ssmd_format_data(
            &archive[start..start + format_len],
        )
        .unwrap();
        assert!(format.audio_data.length > 0, "no audio");
        let audio = format.enc_audio_index.length + format.audio_data.length;
        assert_eq!(estimate, archive.len() as u64 - audio);
    }

    /*A user data byte of the first sector, and an audio byte.*/
    const DATA_BYTE: usize = 100;
    const AUDIO_BYTE: usize = DATA_SECTORS as usize * SECTOR_LEN + 100;

    /*The compressors pass on a read error as its message only, so this
    checks the chunk store's own error gets back to the caller from each,
    as well as from verification.*/
    #[test]
    #[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
    fn a_disc_that_changes_after_chunking_is_reported() {
        assert_input_changed(
            &chunked_then_changed(AUDIO_BYTE).verify(1, |_| {}).unwrap_err(),
        );

        let options = CompressOptions {
            compression_level: 1,
            dictionary_size: 4096,
            dictionary_training: DictionaryTraining::Fast,
            worker_threads: 2,
        };
        let write = |_: &[u8]| Ok::<(), SpriteShrinkCDError>(());
        // The audio is compressed first, by FLAC, and the data after it.
        for changed in [AUDIO_BYTE, DATA_BYTE] {
            let error = chunked_then_changed(changed)
                .compress(options, write, |_| {})
                .unwrap_err();
            assert_input_changed(&error);
        }
    }

    /*Classifying the sectors and cutting them up used to take a read each,
    which doubled the reading when the discs didn't fit in the system's
    file cache.*/
    #[test]
    fn chunking_discs_reads_each_disc_once() {
        let image = disc_image();
        let size = image.len() as u64;
        let bytes_read = Arc::new(AtomicU64::new(0));
        let read = {
            let bytes_read = Arc::clone(&bytes_read);
            move |_: usize, _: usize, offset: u64, buf: &mut [u8]| {
                let start = usize::try_from(offset).unwrap();
                buf.copy_from_slice(&image[start..start + buf.len()]);
                bytes_read.fetch_add(buf.len() as u64, Ordering::Relaxed);
                Ok::<(), SpriteShrinkCDError>(())
            }
        };
        chunk_discs::<u64, _, _, _, _>(
            vec![disc("a", size), disc("b", size)],
            read,
            || false,
            chunk_options(1024),
            |_| {},
        )
        .unwrap();
        assert_eq!(bytes_read.load(Ordering::Relaxed), 2 * size);
    }

    /*Verification counts discs in table of contents order, sorted by
    name; the name was looked up in the order the discs were given, so
    this named "b".*/
    #[test]
    fn a_disc_that_does_not_rebuild_is_named() {
        let image = Arc::new(disc_image());
        let size = image.len() as u64;
        let read = move |_: usize, _: usize, offset: u64, buf: &mut [u8]| {
            let start = usize::try_from(offset).unwrap();
            buf.copy_from_slice(&image[start..start + buf.len()]);
            Ok::<(), SpriteShrinkCDError>(())
        };
        let mut chunked = chunk_discs::<u64, _, _, _, _>(
            vec![disc("b", size), disc("a", size)],
            read,
            || false,
            ChunkOptions {
                window_size: 1024,
                worker_threads: 2,
                storage: ChunkStorage::Memory,
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(chunked.toc()[0].filename, "a");
        chunked.manifests[0].integrity_hash ^= 1;

        let error = chunked.verify(2, |_| {}).unwrap_err();
        assert!(
            matches!(
                &error,
                SpriteShrinkCDError::Compress(CompressError::DiscDoesNotRebuild { disc, .. })
                    if disc == "a"
            ),
            "{error:?}"
        );
    }

    #[test]
    fn two_discs_whose_names_differ_only_in_case_are_refused() {
        let read = |_: usize,
                    _: usize,
                    _: u64,
                    _: &mut [u8]|
         -> Result<(), SpriteShrinkCDError> {
            panic!("nothing should be read")
        };
        let result = chunk_discs::<u64, _, _, _, _>(
            vec![disc("Disc", 0), disc("disc", 0)],
            read,
            || false,
            ChunkOptions {
                window_size: 1024,
                worker_threads: 1,
                storage: ChunkStorage::Memory,
            },
            |_| {},
        );
        assert!(
            matches!(
                result,
                Err(SpriteShrinkCDError::Compress(CompressError::DuplicateDiscName(ref name)))
                    if name == "disc"
            ),
            "{result:?}"
        );
    }

    /*The reader's hash is stored as the disc's, so it must cover every
    byte, once, in order.*/
    #[test]
    fn the_sector_reader_hashes_the_disc_and_refuses_reads_out_of_order() {
        // Two blocks and a part, so a block boundary is crossed.
        let sectors = 2 * READ_BLOCK_SECTORS + 3;
        let disc: Vec<u8> = (0..sectors * SECTOR_LEN)
            .map(|i| u8::try_from(i % 253).unwrap())
            .collect();
        let mut source = io::Cursor::new(&disc);
        let mut reader = HashingSectorReader::new(&mut source);
        for (index, expected) in disc.chunks(SECTOR_LEN).enumerate() {
            let sector =
                reader.read_sector(u32::try_from(index).unwrap()).unwrap();
            assert_eq!(sector.as_slice(), expected, "sector {index}");
        }
        assert_eq!(reader.finish(), xxhash_rust::xxh3::xxh3_64(&disc));

        let mut source = io::Cursor::new(&disc);
        let mut reader = HashingSectorReader::new(&mut source);
        reader.read_sector(0).unwrap();
        reader.read_sector(2).unwrap_err();
    }
}
