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
    cmp::min,
    collections::HashSet,
    error::Error,
    hash::Hasher,
    io::{self, Read, Seek, SeekFrom},
    num::NonZeroUsize,
    ops::Range,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
};

use bitcode::Encode;
use dashmap::{DashMap, mapref::entry::Entry};
use fastcdc::v2020::{Normalization, StreamCDC};
use sprite_shrink::{
    MAX_DICTIONARY_SIZE, MAX_WINDOW_SIZE, MIN_WINDOW_SIZE, SS_SEED,
    ArchiveBuilder, ChunkHasher, ChunkLocation, ChunkOptions, ChunkStorage,
    CompressOptions, CompressedArchive, Hashable, IsCancelled, Progress,
    SpriteShrinkError, check_entry_name,
};
use thiserror::Error;
use xxhash_rust::xxh3::Xxh3;

use crate::{
    analyze::file_sector_counts,
    cue_parser::parse_cue,
    disc_reader::SECTOR_LEN,
    encode::{SSMDPrefix, SsmdChunkOrder, build_ssmd_prefix, ssmd_chunk_order},
    flac::compress_audio_blocks,
    lib_error_handling::SpriteShrinkCDError,
    lib_structs::{
        ContentBlock, CueSheet, DataChunkLayout, DiscManifest,
        ExceptionRegistry, SSMDTocEntry, SectorMap, SectorType,
        SubheaderRegistry,
    },
    mapper::{SectorDataProvider, analyze_and_map_disc, disc_files, rle_encode_map},
    reconstruction::{ReconstructionError, verify_disc_integrity},
    stream::{SectorRegionStream, UserDataStream},
};

/// Errors from compressing discs.
#[derive(Debug, Error)]
pub enum CompressError {
    /// The window size is outside [`MIN_WINDOW_SIZE`] to
    /// [`MAX_WINDOW_SIZE`].
    #[error("Window size {0} is outside the supported range \
        ({MIN_WINDOW_SIZE} to {MAX_WINDOW_SIZE} bytes)")]
    InvalidWindowSize(u64),

    /// The dictionary size is more than [`MAX_DICTIONARY_SIZE`], or than a
    /// 32-bit target can address.
    #[error("Dictionary size {0} is more than this build supports \
        (at most {MAX_DICTIONARY_SIZE} bytes)")]
    InvalidDictionarySize(u64),

    /// Two discs have names that are the same ignoring case. Extraction
    /// writes each disc as `<name>.bin` and `<name>.cue`, and Windows and
    /// macOS would put both in one file.
    #[error("Two discs are named {0:?}, ignoring case")]
    DuplicateDiscName(String),

    /// A disc that is only extracted as its original files (a GD-ROM, or a
    /// disc with sessions) has a file that can't be written back under its
    /// name, so the disc could be archived but never extracted.
    #[error("{disc}: {problem} GD-ROMs and discs with sessions are only \
        extracted as their original files.")]
    UnusableFileNames { disc: String, problem: SplitBinsProblem },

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
    #[error("{disc} doesn't rebuild: its stored hash is {stored}, the \
        rebuilt disc's is {rebuilt}")]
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
pub enum SplitBinsProblem {
    /// A `FILE` name fails [`check_entry_name`].
    #[error("{0}")]
    UnusableName(#[source] SpriteShrinkError),

    /// A `FILE` name is used twice, or by the CUE sheet, ignoring case.
    #[error("Its FILE name {0:?} is used twice, or by the CUE sheet, \
        ignoring case.")]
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

/// Progress of [`chunk_discs`], in bytes of the discs. Each disc is read
/// twice, and each read adds up to the disc's size.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiscProgress {
    /// Bytes read to hash the disc and sort its sectors.
    Classified(u64),
    /// Bytes read to cut the disc's data into chunks and its audio into
    /// blocks.
    Chunked(u64),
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
pub fn parse_cue_sheet(name: &str, text: &str) -> Result<CueSheet, SpriteShrinkCDError> {
    Ok(parse_cue(name, text)?)
}

/// Why `sheet`'s files can't all be written back under their own names
/// beside its CUE sheet, as extraction with split files writes them, or
/// `None` if they can.
///
/// [`chunk_discs`] refuses a disc that is only extracted that way
/// ([`CueSheet::keeps_layout`]) if this finds a problem. Any other disc can
/// still be extracted as one BIN file, so a host may warn instead.
#[must_use]
pub fn split_bins_problem(sheet: &CueSheet) -> Option<SplitBinsProblem> {
    let mut seen = HashSet::new();
    seen.insert(format!("{}.cue", sheet.source_filename).to_lowercase());
    for file in &sheet.files {
        if let Err(err) = check_entry_name(&file.name) {
            return Some(SplitBinsProblem::UnusableName(err.into()));
        }
        if !seen.insert(file.name.to_lowercase()) {
            return Some(SplitBinsProblem::RepeatedName(file.name.clone()));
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
            return Err(CompressError::Internal("an empty chunk location".to_string()).into());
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

/// A run of sectors of one type on a disc.
#[derive(Clone, Copy, Debug)]
struct SectorRun {
    disc: usize,
    start: u32,
    length: u32,
    sector_type: SectorType,
}

/// `value` as an index or length in memory.
fn in_memory(value: u64) -> Result<usize, SpriteShrinkCDError> {
    usize::try_from(value).map_err(|error| {
        CompressError::Internal(format!("{value} bytes don't fit in memory: {error}")).into()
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
            ChunkStorage::Memory => Self::Memory(DashMap::with_hasher(ChunkHasher::default())),
            ChunkStorage::Source => Self::Source(DashMap::with_hasher(ChunkHasher::default())),
        }
    }

    /// Adds a chunk found at `location`, whose bytes `data` gives if the
    /// store keeps them. The first copy of a hash is kept; in `Source` mode
    /// the location kept is the lowest, so it doesn't depend on which thread
    /// got there first. Returns whether the hash was new.
    fn insert(&self, hash: H, data: impl FnOnce() -> Vec<u8>, location: Location) -> bool {
        /*Most repeats are already stored, and a lookup takes only a shared
        lock on the map's shard, where `entry` takes it exclusively. Each
        lookup's guard is gone before `entry` locks the same shard.*/
        let stored = match self {
            Self::Memory(map) => map.contains_key(&hash),
            Self::Source(map) => map.get(&hash).is_some_and(|stored| location >= *stored),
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

/// What the chunked discs share with the fetch callbacks given to
/// verification and the compressors, which must own what they use.
struct Shared<H, R, C> {
    discs: Vec<DiscInput>,
    /// Where each disc's files end in the disc, as `discs` lists them.
    file_ends: Vec<Vec<u64>>,
    read: R,
    cancelled: C,
    data: Store<H>,
    audio: Store<H>,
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
    fn restore(kept: Arc<Self>, error: SpriteShrinkCDError) -> SpriteShrinkCDError {
        if error.is_cancelled() {
            return error;
        }
        Arc::into_inner(kept)
            .and_then(|kept| kept.0.into_inner())
            .unwrap_or(error)
    }
}

/// Discs analysed and split into chunks and blocks by [`chunk_discs`],
/// ready to be checked and compressed.
pub struct ChunkedDiscs<H, R, C> {
    shared: Arc<Shared<H, R, C>>,
    /// One entry per disc, sorted by name, without the `.bin` the archive
    /// adds.
    toc: Vec<SSMDTocEntry>,
    /// One manifest per disc, in `toc` order.
    manifests: Vec<DiscManifest<H>>,
    exception_index: Vec<u64>,
    exception_blob: Vec<u8>,
    subheader_table: Vec<[u8; 8]>,
    /// The total size of the unique data chunks.
    data_size: u64,
    /// The total size of the unique audio blocks.
    audio_size: u64,
}

impl<H, R, C> std::fmt::Debug for ChunkedDiscs<H, R, C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkedDiscs")
            .field("discs", &self.toc.len())
            .field("data_size", &self.data_size)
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
            .map(|_| scope.spawn(|| {
                let mut done = Vec::new();
                while !failed.load(Ordering::Relaxed) {
                    let Some(&index) = order.get(next.fetch_add(1, Ordering::Relaxed))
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
            }))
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

impl<H, R, C, E> Shared<H, R, C>
where
    H: Hashable,
    R: Fn(usize, usize, u64, &mut [u8]) -> Result<(), E>,
    C: Fn() -> bool,
    E: Error + IsCancelled + Send + Sync + 'static,
{
    fn name(&self, disc: usize) -> String {
        self.discs.get(disc)
            .map_or_else(String::new, |input| input.sheet.source_filename.clone())
    }

    /// Fills `buf` with disc `disc`'s bytes from `offset`, reading across
    /// its files where it must.
    fn read_disc(&self, disc: usize, offset: u64, buf: &mut [u8]) -> Result<(), SpriteShrinkCDError> {
        let ends = self.file_ends.get(disc).ok_or_else(|| {
            CompressError::Internal(format!("no disc {disc}"))
        })?;
        let mut position = offset;
        let mut rest = buf;
        while !rest.is_empty() {
            // The first file that ends after the position holds it. An empty
            // file ends where the one before it does, so it's never picked.
            let file = ends.iter().position(|&end| position < end).ok_or_else(|| {
                CompressError::Internal(format!(
                    "a read at {position} is past the end of disc {disc}"
                ))
            })?;
            let start = file.checked_sub(1).and_then(|before| ends.get(before)).copied()
                .unwrap_or(0);
            let end = ends.get(file).copied().unwrap_or(start);
            let in_file = usize::try_from(end - position).unwrap_or(usize::MAX)
                .min(rest.len());
            let (now, after) = rest.split_at_mut(in_file);
            (self.read)(disc, file, position - start, now).map_err(callback_error)?;
            position += in_file as u64;
            rest = after;
        }
        Ok(())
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
            self.read_disc(first.disc, start * SECTOR_BYTES, &mut raw)?;

            for &(hash, location) in group {
                let (chunk_start, chunk_end) = location.sectors()?;
                let sectors = raw
                    .get(in_memory((chunk_start - start) * SECTOR_BYTES)?
                        ..in_memory((chunk_end - start + 1) * SECTOR_BYTES)?)
                    .ok_or_else(|| CompressError::Internal(
                        "a merged read is shorter than its chunks".to_string()
                    ))?;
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
                        payload.extend_from_slice(sector.get(range.clone()).unwrap_or_default());
                    }
                    payload.get(wanted)
                };
                let bytes = bytes.ok_or_else(|| CompressError::Internal(
                    "a chunk's sectors are shorter than the chunk".to_string()
                ))?;
                if H::from_bytes_with_seed(bytes) != hash {
                    return Err(CompressError::InputChanged(self.name(location.disc)).into());
                }
                visit(bytes);
            }
        }
        Ok(())
    }

    /// The bytes of each chunk or block in `hashes`, in order.
    fn get(&self, kind: Kind, hashes: &[H]) -> Result<Vec<Vec<u8>>, SpriteShrinkCDError> {
        if (self.cancelled)() {
            return Err(cancelled());
        }
        let store = match kind {
            Kind::Data => &self.data,
            Kind::Audio => &self.audio,
        };
        let missing = |hash: H| -> SpriteShrinkCDError {
            CompressError::Internal(format!("{kind:?} chunk {hash:?} is missing from the store"))
                .into()
        };
        match store {
            Store::Memory(map) => hashes.iter().map(|&hash| {
                map.get(&hash).map(|chunk| chunk.clone()).ok_or_else(|| missing(hash))
            }).collect(),
            Store::Source(map) => {
                let located = hashes.iter()
                    .map(|&hash| {
                        let location = map.get(&hash).map(|location| *location)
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

    /// Classifies disc `disc`'s sectors, cuts its data into chunks and its
    /// audio into blocks, adds them to the stores, and returns its manifest
    /// with the sizes of the new data and audio. `stop` is set when another
    /// disc has failed.
    fn chunk_disc<P>(
        &self,
        disc: usize,
        sizes: ChunkerSizes,
        registries: (&SubheaderRegistry, &ExceptionRegistry),
        stop: &AtomicBool,
        progress: &P,
    ) -> Result<(DiscManifest<H>, u64, u64), SpriteShrinkCDError>
    where
        P: Fn(DiscProgress) + Sync,
    {
        let input = self.discs.get(disc).ok_or_else(|| {
            CompressError::Internal(format!("no disc {disc}"))
        })?;
        let sheet = &input.sheet;
        let sector_counts = sector_counts(input)?;
        let files = disc_files(sheet, &sector_counts)?;
        let disc_len = input.file_sizes.iter().sum();

        let classified = |bytes: u64| progress(DiscProgress::Classified(bytes));
        let chunked = |bytes: u64| progress(DiscProgress::Chunked(bytes));

        let mut reader = DiscReader::new(self, disc, disc_len, stop, &classified);
        let mut hashing = HashingSectorReader::new(&mut reader);
        let analysed = analyze_and_map_disc(
            sheet,
            &sector_counts,
            &mut hashing,
            registries.0,
            registries.1,
        );
        /*Classification read every sector, so this is the whole disc's hash.
        Verification and extraction check the rebuilt disc against it.*/
        let integrity_hash = hashing.finish();
        let analysed = reader.error_or(analysed)?;
        reader.start_pass(&chunked);

        let rle_sector_map = rle_encode_map(&analysed.sector_map);
        let mut data_stream_layout = Vec::new();
        let mut audio_block_map = Vec::new();
        let mut new_data = 0_u64;
        let mut new_audio = 0_u64;
        let mut run_start = 0_u32;

        for &(run_length, sector_type) in &rle_sector_map.runs {
            let run = SectorRun { disc, start: run_start, length: run_length, sector_type };
            let result = if let Some(range) = sector_type.user_data_range() {
                self.chunk_data_run(
                    &mut reader,
                    run,
                    range,
                    sizes,
                    &mut data_stream_layout,
                    &mut new_data,
                )
            } else if matches!(
                sector_type,
                SectorType::Audio | SectorType::PregapAudio | SectorType::ZeroedAudio
            ) {
                self.cut_audio_run(&mut reader, run, &mut audio_block_map, &mut new_audio)
            } else {
                Ok(())
            };
            reader.error_or(result)?;
            run_start += run_length;
        }
        reader.finish_pass();

        let manifest = DiscManifest {
            files,
            lba_map: analysed.lba_map,
            rle_sector_map,
            audio_block_map,
            data_stream_layout,
            subheader_index: analysed.subheader_index,
            disc_exception_index: analysed.exception_index,
            integrity_hash,
        };
        Ok((manifest, new_data, new_audio))
    }

    /// Cuts one run of data sectors of one type into chunks of its user
    /// data, the bytes `range` of each sector, adding them to the data store
    /// and the disc's layout.
    fn chunk_data_run(
        &self,
        reader: &mut DiscReader<'_, H, R, C>,
        run: SectorRun,
        range: Range<usize>,
        sizes: ChunkerSizes,
        layout: &mut Vec<DataChunkLayout<H>>,
        new_bytes: &mut u64,
    ) -> Result<(), SpriteShrinkCDError> {
        let payload = (
            u16::try_from(range.start).unwrap_or(u16::MAX),
            u16::try_from(range.end).unwrap_or(u16::MAX),
        );
        let run_map = SectorMap {
            sectors: vec![run.sector_type; run.length as usize],
        };
        let mut run_stream = SectorRegionStream::new(reader, run.start, run.length);
        let user_data = UserDataStream::new(&mut run_stream, &run_map);
        let chunker = StreamCDC::with_level_and_seed(
            user_data,
            sizes.min,
            sizes.avg,
            sizes.max,
            Normalization::Level0,
            SS_SEED,
        );
        for chunk in chunker {
            if (self.cancelled)() {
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
                *new_bytes += u64::from(length);
            }
            layout.push(DataChunkLayout { hash, uncomp_len: length });
        }
        Ok(())
    }

    /// Cuts one run of audio sectors into blocks of up to
    /// [`AUDIO_BLOCK_SECTORS`] sectors, adding them to the audio store and
    /// the disc's block map.
    fn cut_audio_run(
        &self,
        reader: &mut DiscReader<'_, H, R, C>,
        run: SectorRun,
        blocks: &mut Vec<ContentBlock<H>>,
        new_bytes: &mut u64,
    ) -> Result<(), SpriteShrinkCDError> {
        let mut run_stream = SectorRegionStream::new(reader, run.start, run.length);
        let mut block = vec![0_u8; AUDIO_BLOCK_SECTORS as usize * SECTOR_LEN];
        let mut done = 0_u32;
        while done < run.length {
            if (self.cancelled)() {
                return Err(cancelled());
            }
            let sectors = min(AUDIO_BLOCK_SECTORS, run.length - done);
            let bytes = block.get_mut(..sectors as usize * SECTOR_LEN).ok_or_else(|| {
                CompressError::Internal("an audio block is too long".to_string())
            })?;
            run_stream.read_exact(bytes)?;

            let hash = H::from_bytes_with_seed(bytes);
            let start_sector = run.start + done;
            /*An audio block's region is the whole disc, every byte of each
            sector, so blocks next to each other are read back together.*/
            let length = u32::try_from(bytes.len()).map_err(|error| {
                CompressError::Internal(format!("an audio block is too long: {error}"))
            })?;
            let location = Location {
                disc: run.disc,
                first_sector: 0,
                offset: u64::from(start_sector) * SECTOR_BYTES,
                length,
                payload: WHOLE_SECTOR,
            };
            if self.audio.insert(hash, || bytes.to_vec(), location) {
                *new_bytes += u64::from(location.length);
            }
            blocks.push(ContentBlock {
                start_sector,
                sector_count: sectors,
                content_hash: hash,
                sector_type: run.sector_type,
            });
            done += sectors;
        }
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
pub(crate) fn sector_counts(input: &DiscInput) -> Result<Vec<u32>, SpriteShrinkCDError> {
    let files = &input.sheet.files;
    if input.file_sizes.len() != files.len() {
        return Err(CompressError::FileCountMismatch {
            disc: input.sheet.source_filename.clone(),
            sizes: input.file_sizes.len(),
            files: files.len(),
        }.into());
    }
    file_sector_counts(
        files.iter().map(|file| file.name.as_str()).zip(input.file_sizes.iter().copied())
    )
}

/// A disc's bytes through the host's read callback, for the analysis.
///
/// Reads the host in pieces of [`DISC_READ_SIZE`] bytes and serves the
/// sector reads above it from them. Keeps the callback's error, which `Read`
/// can only report as an `io::Error`.
///
/// Each pass over the disc reports through its own progress callback and
/// adds exactly the disc's length: bytes read twice aren't counted again,
/// and bytes a pass skips are added when it ends.
struct DiscReader<'a, H, R, C> {
    shared: &'a Shared<H, R, C>,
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

impl<'a, H, R, C, E> DiscReader<'a, H, R, C>
where
    H: Hashable,
    R: Fn(usize, usize, u64, &mut [u8]) -> Result<(), E>,
    C: Fn() -> bool,
    E: Error + IsCancelled + Send + Sync + 'static,
{
    fn new(
        shared: &'a Shared<H, R, C>,
        disc: usize,
        len: u64,
        stop: &'a AtomicBool,
        report: &'a (dyn Fn(u64) + Sync),
    ) -> Self {
        Self {
            shared,
            disc,
            len,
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

    /// Ends the pass in progress and starts one reporting to `report`, from
    /// the disc's start.
    fn start_pass(&mut self, report: &'a (dyn Fn(u64) + Sync)) {
        self.finish_pass();
        self.report = report;
        self.counted = 0;
        self.position = 0;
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
    fn error_or<T>(&mut self, result: Result<T, SpriteShrinkCDError>) -> Result<T, SpriteShrinkCDError> {
        match (result, self.error.take()) {
            (Ok(value), None) => Ok(value),
            (_, Some(error)) | (Err(error), None) => Err(error),
        }
    }

    /// Reads the next piece of the disc from `position` into `buf`.
    fn fill(&mut self) -> io::Result<()> {
        if (self.shared.cancelled)() || self.stop.load(Ordering::Relaxed) {
            self.error = Some(cancelled());
            return Err(io::Error::other("the run was stopped"));
        }
        let length = usize::try_from(self.len - self.position).unwrap_or(usize::MAX)
            .min(DISC_READ_SIZE);
        self.buf.resize(length, 0);
        self.buf_start = self.position;
        if let Err(error) = self.shared.read_disc(self.disc, self.position, &mut self.buf) {
            self.buf.clear();
            self.error = Some(error);
            return Err(io::Error::other("the disc read callback failed"));
        }
        Ok(())
    }
}

impl<H, R, C, E> Read for DiscReader<'_, H, R, C>
where
    H: Hashable,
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
        let start = usize::try_from(self.position - self.buf_start).unwrap_or(usize::MAX);
        let available = self.buf.get(start..).unwrap_or_default();
        let length = available.len().min(buf.len());
        let (Some(to), Some(from)) = (buf.get_mut(..length), available.get(..length)) else {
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

impl<H, R, C> Seek for DiscReader<'_, H, R, C> {
    /// Moves the position. Seeking past the end is allowed, and a `read`
    /// there returns 0.
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let position = match pos {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
        };
        self.position = position.ok_or_else(|| io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid seek to a negative or overflowing position",
        ))?;
        Ok(self.position)
    }
}

/// Reads a disc's sectors for `analyze_and_map_disc` a block at a time,
/// hashing each block with XXH3-64 as it's read, so the disc is hashed and
/// classified in one read of it.
///
/// `analyze_and_map_disc` reads every sector once, in order, from the
/// first. A sector asked for out of order is an error, as the hash would
/// otherwise be of the wrong bytes.
struct HashingSectorReader<'a, S> {
    source: &'a mut S,
    hasher: Xxh3,
    /// The block read last.
    block: Vec<u8>,
    /// Bytes of `block` already returned.
    used: usize,
    /// The sector the next call must ask for.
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
    fn read_sector(&mut self, sector_index: u32) -> io::Result<[u8; SECTOR_LEN]> {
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
        let bytes = self.block.get(self.used..self.used + SECTOR_LEN)
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        let mut sector = [0u8; SECTOR_LEN];
        sector.copy_from_slice(bytes);
        self.used += SECTOR_LEN;
        self.next_sector += 1;
        Ok(sector)
    }
}

/// Checks the discs' names, before anything is read: each must pass
/// [`check_entry_name`] as `<name>.bin`, no two may be the same ignoring
/// case, and a disc only extracted as its original files must have files
/// that can be written back.
pub(crate) fn check_disc_names(discs: &[DiscInput]) -> Result<(), SpriteShrinkCDError> {
    let mut names = HashSet::with_capacity(discs.len());
    for disc in discs {
        let name = &disc.sheet.source_filename;
        check_entry_name(&format!("{name}.bin")).map_err(SpriteShrinkError::from)?;
        if !names.insert(name.to_lowercase()) {
            return Err(CompressError::DuplicateDiscName(name.clone()).into());
        }
        if disc.sheet.keeps_layout()
            && let Some(problem) = split_bins_problem(&disc.sheet)
        {
            return Err(CompressError::UnusableFileNames {
                disc: name.clone(),
                problem,
            }.into());
        }
    }
    Ok(())
}

/// Sorts every disc's sectors into audio, data and exceptions, cuts the
/// data into content-defined chunks and the audio into blocks, and keeps
/// each unique chunk and block until it's compressed.
///
/// Each disc is read twice through `read`, from start to end: once to hash
/// it and sort its sectors, and once to cut it up. Discs are handled on up
/// to `options.worker_threads` threads at once.
///
/// # Arguments
///
/// * `discs`: The discs, in any order; the archive lists them by name.
/// * `read`: Fills the buffer it's given with the bytes of file `file` of
///   disc `disc` (indexes into `discs` and its sheet's `FILE` lines)
///   starting at `offset`, all of them, or returns an error. Called from
///   several threads at once, so it must use positioned reads, not a shared
///   position. In [`ChunkStorage::Source`] mode it's called again until
///   compression finishes. An error whose `is_cancelled` is true stops the
///   run as a cancellation.
/// * `cancelled`: Returns true to stop the run. Checked between chunks and
///   reads, until compression finishes.
/// * `options`: The window size, threads and storage.
/// * `progress`: Called with the bytes each read of a disc has covered,
///   from several threads at once.
///
/// # Errors
///
/// - `CompressError::InvalidWindowSize` for a window size outside
///   [`MIN_WINDOW_SIZE`] to [`MAX_WINDOW_SIZE`].
/// - `SpriteShrinkError::Parsing` for a disc name that readers would
///   refuse, `CompressError::DuplicateDiscName` for two discs with one
///   name, and `CompressError::UnusableFileNames` for a disc only extracted
///   as its original files whose files can't be written back.
/// - `CompressError::FileCountMismatch`, `AnalysisError::MalformedBin` or
///   `AnalysisError::TooManySectors` for file sizes that don't fit the
///   sheet, or the mapper's errors for a sheet that doesn't fit the files.
/// - `SpriteShrinkCDError::External` for an error from `read`.
/// - A cancellation if `cancelled` returns true, or `read` reports one.
pub fn chunk_discs<H, R, C, E, P>(
    discs: Vec<DiscInput>,
    read: R,
    cancelled: C,
    options: ChunkOptions,
    progress: P,
) -> Result<ChunkedDiscs<H, R, C>, SpriteShrinkCDError>
where
    H: Hashable + Ord,
    R: Fn(usize, usize, u64, &mut [u8]) -> Result<(), E> + Send + Sync + 'static,
    C: Fn() -> bool + Send + Sync + 'static,
    E: Error + IsCancelled + Send + Sync + 'static,
    P: Fn(DiscProgress) + Sync,
{
    let avg_size = u32::try_from(options.window_size)
        .ok()
        .filter(|_| (MIN_WINDOW_SIZE..=MAX_WINDOW_SIZE).contains(&options.window_size))
        .ok_or(CompressError::InvalidWindowSize(options.window_size))?;
    /*At most 4 MiB, so four times it still fits in a u32.*/
    let sizes = ChunkerSizes { min: avg_size / 4, avg: avg_size, max: avg_size * 4 };

    check_disc_names(&discs)?;
    let mut file_ends = Vec::with_capacity(discs.len());
    for disc in &discs {
        sector_counts(disc)?;
        file_ends.push(disc.file_sizes.iter().scan(0_u64, |end, &size| {
            *end += size;
            Some(*end)
        }).collect());
    }

    let shared = Shared {
        discs,
        file_ends,
        read,
        cancelled,
        data: Store::new(options.storage),
        audio: Store::new(options.storage),
    };
    let subheaders = SubheaderRegistry::default();
    let exceptions = ExceptionRegistry::default();
    let data_size = AtomicU64::new(0);
    let audio_size = AtomicU64::new(0);

    /*The largest discs start first.*/
    let mut order: Vec<usize> = (0..shared.discs.len()).collect();
    order.sort_by_key(|&disc| std::cmp::Reverse(
        shared.discs.get(disc).map_or(0, |input| input.file_sizes.iter().sum::<u64>())
    ));
    let mut chunked = run_jobs(&order, worker_count(options.worker_threads), |disc, stop| {
        let (manifest, new_data, new_audio) = shared.chunk_disc(
            disc,
            sizes,
            (&subheaders, &exceptions),
            stop,
            &progress,
        )?;
        data_size.fetch_add(new_data, Ordering::Relaxed);
        audio_size.fetch_add(new_audio, Ordering::Relaxed);
        Ok(manifest)
    })?;

    /*Sorted by name, the order of the table of contents. Names are unique,
    so the order is the same whichever sort does it.*/
    chunked.sort_unstable_by_key(|(disc, _)| {
        shared.discs.get(*disc).map(|input| input.sheet.source_filename.as_str())
    });

    // The discs registered subheaders and exceptions in thread order.
    // Sorting both tables and renumbering every disc against them makes the
    // archive the same on every run.
    let subheader_table = subheaders.sorted_table()?;
    let exception_table = exceptions.sorted_table()?;

    let mut toc = Vec::with_capacity(chunked.len());
    let mut manifests = Vec::with_capacity(chunked.len());
    for (disc, mut manifest) in chunked {
        subheader_table.renumber(&mut manifest.subheader_index)?;
        exception_table.renumber(&mut manifest.disc_exception_index)?;
        let sector_count: u64 = manifest.rle_sector_map.runs.iter()
            .map(|&(run, _)| u64::from(run))
            .sum();
        toc.push(SSMDTocEntry {
            filename: shared.name(disc),
            collection_id: shared.discs.get(disc).map_or(crate::NO_COLLECTION, |input| input.collection_id),
            uncompressed_size: sector_count * SECTOR_BYTES,
        });
        manifests.push(manifest);
    }

    Ok(ChunkedDiscs {
        shared: Arc::new(shared),
        toc,
        manifests,
        exception_index: exception_table.index,
        exception_blob: exception_table.blob,
        subheader_table: subheader_table.entries,
        data_size: data_size.into_inner(),
        audio_size: audio_size.into_inner(),
    })
}

impl<H, R, C, E> ChunkedDiscs<H, R, C>
where
    H: Hashable + std::fmt::Display + Ord + Encode,
    R: Fn(usize, usize, u64, &mut [u8]) -> Result<(), E> + Send + Sync + 'static,
    C: Fn() -> bool + Send + Sync + 'static,
    E: Error + IsCancelled + Send + Sync + 'static,
{
    /// The total size in bytes of the unique data chunks and audio blocks.
    #[must_use]
    pub fn unique_size(&self) -> u64 {
        self.data_size + self.audio_size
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
    ) -> impl Fn(&[H]) -> Result<Vec<Vec<u8>>, SpriteShrinkCDError> + Send + Sync + 'static {
        move |hashes: &[H]| shared.get(kind, hashes)
    }

    /// A fetch callback for a compressor, reading `kind` from the store,
    /// whose errors are kept in `kept`.
    fn compressor_fetcher(
        shared: Arc<Shared<H, R, C>>,
        kind: Kind,
        kept: &Arc<StoreError>,
    ) -> impl Fn(&[H]) -> Result<Vec<Vec<u8>>, SpriteShrinkError> + Send + Sync + 'static {
        let kept = Arc::clone(kept);
        move |hashes: &[H]| shared.get(kind, hashes).map_err(|error| kept.keep(error))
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
    /// - `CompressError::DiscDoesNotRebuild` naming a disc that doesn't
    ///   rebuild, with both hashes.
    /// - `CompressError::InputChanged` in [`ChunkStorage::Source`] mode.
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
        order.sort_by_key(|&disc| std::cmp::Reverse(
            self.toc.get(disc).map_or(0, |entry| entry.uncompressed_size)
        ));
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
    fn verify_error(&self, disc: usize, error: SpriteShrinkCDError) -> SpriteShrinkCDError {
        match error {
            SpriteShrinkCDError::External(boxed) => match boxed.downcast::<SpriteShrinkCDError>() {
                Ok(store) => *store,
                Err(other) => SpriteShrinkCDError::External(other),
            },
            SpriteShrinkCDError::Reconstruction(ReconstructionError::HashMismatchError {
                orig_hash,
                calc_hash,
            }) => CompressError::DiscDoesNotRebuild {
                /*`disc` is a place in the table of contents, which is sorted
                by name, not in the order the discs were given.*/
                disc: self.toc.get(disc).map_or_else(String::new, |entry| entry.filename.clone()),
                stored: orig_hash,
                rebuilt: calc_hash,
            }.into(),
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
    /// - `CompressError::InvalidDictionarySize` if the dictionary size is
    ///   more than [`MAX_DICTIONARY_SIZE`], or than a 32-bit target can
    ///   address, before anything is compressed.
    /// - The compressors' errors; an error from `write` comes back with its
    ///   message only.
    /// - `CompressError::InputChanged` in [`ChunkStorage::Source`] mode.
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
            return Err(CompressError::InvalidDictionarySize(options.dictionary_size).into());
        }
        let Self {
            shared,
            mut toc,
            manifests,
            exception_index,
            exception_blob,
            subheader_table,
            data_size,
            ..
        } = self;
        let progress = Arc::new(progress);
        /*The compressors take one error type for reading and writing.*/
        let mut write_out = |bytes: &[u8]| write(bytes).map_err(|error| {
            if error.is_cancelled() {
                SpriteShrinkError::Cancelled
            } else {
                SpriteShrinkError::External(Box::new(error))
            }
        });

        let SsmdChunkOrder { data: data_order, audio: audio_order } =
            ssmd_chunk_order(&manifests);

        let mut audio_block_index: Vec<(H, ChunkLocation)> = Vec::new();
        let mut audio_blob_size = 0_u64;
        if !audio_order.is_empty() {
            progress(SsmdProgress::Audio { total_blocks: audio_order.len() as u64 });
            let kept = Arc::new(StoreError::default());
            let fetch = Self::compressor_fetcher(Arc::clone(&shared), Kind::Audio, &kept);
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
            ).map_err(|error| StoreError::restore(kept, error))?;
        }
        //The audio is compressed, so its order isn't needed while the data is.
        drop(audio_order);

        /*The closure owns the last handle on the chunk store, so the store
        is freed when the build finishes, before the prefix is built.*/
        let kept = Arc::new(StoreError::default());
        let fetch = Self::compressor_fetcher(shared, Kind::Data, &kept);
        /*The hash list is moved in, so the builder frees it when the build
        finishes.*/
        let mut builder = ArchiveBuilder::new(data_order, data_size, fetch, &mut write_out);
        builder.compression_level(options.compression_level)
            .dictionary_size(options.dictionary_size)
            .dictionary_training(options.dictionary_training)
            .worker_threads(options.worker_threads);
        let data_progress = Arc::clone(&progress);
        let comp = builder
            .with_progress(move |report| data_progress(SsmdProgress::Data(report)))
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
            hash_type: options.hash_type,
        })?;
        Ok(CompressedArchive { prefix, dictionary_size: comp.dictionary_size })
    }
}


#[cfg(test)]
mod tests {
    use sprite_shrink::{DictionaryTraining, HASH_TYPE_XXH3_64};

    use super::*;
    use crate::reconstruction::rebuild_sector_bitwise;

    const DATA_SECTORS: u32 = 40;
    const AUDIO_SECTORS: u32 = 32;

    /// A Mode 1 track of `DATA_SECTORS` sectors, then an audio track of
    /// `AUDIO_SECTORS`, none of whose bytes repeat in a pattern.
    fn disc_image() -> Vec<u8> {
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut noise = |len: usize| -> Vec<u8> {
            (0..len).map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            }).collect()
        };
        let mut image = Vec::new();
        for sector in 0..DATA_SECTORS {
            // Real discs start at MSF 00:02:00, frame 150.
            let rebuilt = rebuild_sector_bitwise(
                &noise(2048), &[0; 8], SectorType::Mode1, 150 + sector, None,
            ).unwrap();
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
        dyn Fn(usize, usize, u64, &mut [u8]) -> Result<(), SpriteShrinkCDError> + Send + Sync
    >;

    /// The disc chunked from source, which then reads back with the byte at
    /// `changed` flipped.
    fn chunked_then_changed(changed: usize) -> ChunkedDiscs<u64, BoxedRead, fn() -> bool> {
        let image = Arc::new(disc_image());
        let size = image.len() as u64;
        let flipped = Arc::new(AtomicBool::new(false));
        let read: BoxedRead = {
            let flipped = Arc::clone(&flipped);
            Box::new(move |_: usize, _: usize, offset: u64, buf: &mut [u8]| {
                let start = usize::try_from(offset).unwrap();
                buf.copy_from_slice(&image[start..start + buf.len()]);
                if flipped.load(Ordering::Relaxed)
                    && let Some(byte) = changed.checked_sub(start).and_then(|at| buf.get_mut(at))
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
            ChunkOptions { window_size: 1024, worker_threads: 2, storage: ChunkStorage::Source },
            |_| {},
        ).unwrap();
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

    /*A user data byte of the first sector, and an audio byte.*/
    const DATA_BYTE: usize = 100;
    const AUDIO_BYTE: usize = DATA_SECTORS as usize * SECTOR_LEN + 100;

    /*The compressors pass on a read error as its message only, so this
    checks the chunk store's own error gets back to the caller from each,
    as well as from verification.*/
    #[test]
    #[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
    fn a_disc_that_changes_after_chunking_is_reported() {
        assert_input_changed(&chunked_then_changed(AUDIO_BYTE).verify(1, |_| {}).unwrap_err());

        let options = CompressOptions {
            compression_level: 1,
            dictionary_size: 4096,
            dictionary_training: DictionaryTraining::Fast,
            worker_threads: 2,
            hash_type: HASH_TYPE_XXH3_64,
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
            ChunkOptions { window_size: 1024, worker_threads: 2, storage: ChunkStorage::Memory },
            |_| {},
        ).unwrap();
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
        let read = |_: usize, _: usize, _: u64, _: &mut [u8]| -> Result<(), SpriteShrinkCDError> {
            panic!("nothing should be read")
        };
        let result = chunk_discs::<u64, _, _, _, _>(
            vec![disc("Disc", 0), disc("disc", 0)],
            read,
            || false,
            ChunkOptions { window_size: 1024, worker_threads: 1, storage: ChunkStorage::Memory },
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
            let sector = reader.read_sector(u32::try_from(index).unwrap()).unwrap();
            assert_eq!(sector.as_slice(), expected, "sector {index}");
        }
        assert_eq!(reader.finish(), xxhash_rust::xxh3::xxh3_64(&disc));

        let mut source = io::Cursor::new(&disc);
        let mut reader = HashingSectorReader::new(&mut source);
        reader.read_sector(0).unwrap();
        reader.read_sector(2).unwrap_err();
    }
}
