//! Compresses files into an SSMC archive: chunking, keeping each unique
//! chunk until it's compressed, checking that every file rebuilds from
//! them, and compression.
//!
//! The library does no I/O. The host gives the name and size of each input
//! and one callback that reads bytes from them, and receives the compressed
//! data through a write callback.

use std::{
    collections::HashSet,
    error::Error,
    fmt::Display,
    io::{self, BufReader, Read},
    num::NonZeroUsize,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
};

use bitcode::Encode;
use dashmap::{DashMap, mapref::entry::Entry};
use fastcdc::v2020::{Normalization, StreamCDC};
use xxhash_rust::xxh3::Xxh3;

use crate::{
    archive::ArchiveBuilder,
    lib_error_handling::{IsCancelled, SpriteShrinkError},
    lib_structs::{
        ChunkHasher, FileManifestParent, Progress, SSAChunkMeta, SSMCTocEntry,
        SerializedData,
    },
    parsing::{SS_SEED, check_entry_name},
    processing::{
        DictionaryTraining, Hashable, ProcessingError, SizeEstimator,
        chunker_sizes,
    },
    serialization::{
        build_ssmc_prefix, serialize_manifests, ssmc_metadata_len,
    },
};

/// How [`chunk_files`] keeps each unique chunk until it's compressed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ChunkStorage {
    /// Keep the chunks' bytes in memory. The fastest, but needs memory for
    /// every unique chunk.
    #[default]
    Memory,
    /// Keep only where each chunk was first found, and read it again from
    /// its input when it's needed, checking its hash. Needs memory only for
    /// that index, about 30 bytes per unique chunk, but every input must
    /// stay readable and unchanged until compression finishes. A chunk that
    /// reads back different gives `ProcessingError::InputChanged`.
    Source,
}

/// One file to compress.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InputFile {
    /// The name stored in the archive's table of contents. Each input's
    /// name must be different.
    pub name: String,
    /// The number of bytes to read from the input.
    pub size: u64,
}

/// Settings for [`chunk_files`].
///
/// # Fields
///
/// * `window_size`: The average chunk size in bytes, from
///   [`MIN_WINDOW_SIZE`] to [`MAX_WINDOW_SIZE`]. Chunks are cut between a
///   quarter of it and four times it.
/// * `worker_threads`: The most files chunked at once. `0` uses the
///   available parallelism.
/// * `storage`: How unique chunks are kept until they're compressed.
///
/// [`MIN_WINDOW_SIZE`]: crate::MIN_WINDOW_SIZE
/// [`MAX_WINDOW_SIZE`]: crate::MAX_WINDOW_SIZE
#[derive(Clone, Copy, Debug)]
pub struct ChunkOptions {
    pub window_size: u64,
    pub worker_threads: usize,
    pub storage: ChunkStorage,
}

/// Settings for [`ChunkedFiles::compress`].
///
/// # Fields
///
/// * `compression_level`: The Zstandard level, 1 to 22.
/// * `dictionary_size`: The largest dictionary to train, in bytes. Under
///   [`MIN_DICTIONARY_SIZE`](crate::MIN_DICTIONARY_SIZE), none is trained.
/// * `dictionary_training`: How the dictionary is trained: on how much of
///   the unique data, and with which zstd trainer.
/// * `worker_threads`: Threads compressing chunks. `0` uses the available
///   parallelism.
/// * `hash_type`: The archive header's hash type, [`HASH_TYPE_XXH3_64`] or
///   [`HASH_TYPE_XXH3_128`], matching the hash type the files were chunked
///   with.
///
/// [`HASH_TYPE_XXH3_64`]: crate::HASH_TYPE_XXH3_64
/// [`HASH_TYPE_XXH3_128`]: crate::HASH_TYPE_XXH3_128
#[derive(Clone, Copy, Debug)]
pub struct CompressOptions {
    pub compression_level: i32,
    pub dictionary_size: u64,
    pub dictionary_training: DictionaryTraining,
    pub worker_threads: usize,
    pub hash_type: u8,
}

/// The most bytes read in one call when chunks that lie end to end in an
/// input are read back together.
const MAX_MERGED_READ: u64 = 1024 * 1024;

/// How much of an input the chunker is given per read call.
const CHUNKING_READ_SIZE: usize = 256 * 1024;

/// How many bytes of chunks a worker handles between progress reports.
const PROGRESS_STEP: u64 = 1024 * 1024;

/// How many of a file's chunks verification reads back at a time.
const VERIFY_BATCH: usize = 256;

/// What [`ChunkedFiles::compress`] returns.
///
/// # Fields
///
/// * `prefix`: Every byte of the archive before the compressed data.
/// * `dictionary_size`: The trained dictionary's size in bytes, which is 0
///   when the chunks were compressed without one: the size asked for was
///   under [`MIN_DICTIONARY_SIZE`](crate::MIN_DICTIONARY_SIZE), or the
///   input had too little distinct data to train one.
#[derive(Clone, Debug)]
pub struct CompressedArchive {
    pub prefix: Vec<u8>,
    pub dictionary_size: u64,
}

/// Where a chunk was first found: the input, and the chunk's offset and
/// length in it. Ordered by input and then offset, so the first location
/// can be chosen whatever order threads find a chunk in.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Location {
    input: usize,
    offset: u64,
    length: u32,
}

/// The unique chunks, keyed by hash.
enum Store<H> {
    Memory(DashMap<H, Vec<u8>, ChunkHasher>),
    Source(DashMap<H, Location, ChunkHasher>),
}

/// What the chunked files share with the read callbacks given to the
/// compressor, which must own what they use.
struct Shared<H, R, C> {
    inputs: Vec<InputFile>,
    read: R,
    cancelled: C,
    store: Store<H>,
}

/// The first error the chunk store raised while the compressor read from it.
///
/// The compressor passes an error from its read callback on as a message
/// only. So the store gives it a stand-in and keeps the error, which the
/// caller gets back as it was raised: an input that changed is
/// `InputChanged`, not an external error.
#[derive(Default)]
struct StoreError(OnceLock<SpriteShrinkError>);

impl StoreError {
    /// Keeps `error` if it's the first, and returns the stand-in to give
    /// the compressor. A cancellation is passed on as it is: the compressor
    /// keeps that.
    fn keep(&self, error: SpriteShrinkError) -> SpriteShrinkError {
        if error.is_cancelled() {
            return error;
        }
        // Only the first is kept; the compressor stops at it.
        let _not_first = self.0.set(error);
        SpriteShrinkError::External("the chunk store failed".into())
    }

    /// The store's error in place of `error`, the compressor's, if the store
    /// raised one. Once the compressor has returned, `kept` is the only
    /// handle left, so the error can be taken out.
    fn restore(kept: Arc<Self>, error: SpriteShrinkError) -> SpriteShrinkError {
        if error.is_cancelled() {
            return error;
        }
        Arc::into_inner(kept)
            .and_then(|kept| kept.0.into_inner())
            .unwrap_or(error)
    }
}

/// Files split into chunks by [`chunk_files`], ready to be checked and
/// compressed.
pub struct ChunkedFiles<H, R, C> {
    shared: Arc<Shared<H, R, C>>,
    serialized: SerializedData<H>,
    /// The XXH3-128 hash of each file, in table of contents order.
    file_hashes: Vec<u128>,
    /// The unique chunks' order and total size, and
    /// [`ChunkedFiles::test_compression`]'s last training sample. Holds the
    /// chunk order in place of `serialized.sorted_hashes`, which is empty.
    estimator: SizeEstimator<H>,
    /// The prefix's bytes other than the dictionary and chunk index, worked
    /// out by the first trial. They don't depend on the dictionary size.
    metadata_len: OnceLock<u64>,
}

impl<H, R, C> std::fmt::Debug for ChunkedFiles<H, R, C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkedFiles")
            .field("files", &self.file_hashes.len())
            .field("unique_chunks", &self.estimator.hashes().len())
            .field("unique_size", &self.estimator.total_data_size())
            .finish_non_exhaustive()
    }
}

/// A callback's error as a `SpriteShrinkError`, keeping a cancellation a
/// cancellation.
fn callback_error<E>(error: E) -> SpriteShrinkError
where
    E: Error + IsCancelled + Send + Sync + 'static,
{
    if error.is_cancelled() {
        SpriteShrinkError::Cancelled
    } else {
        SpriteShrinkError::External(Box::new(error))
    }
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
/// stop early; it should then return `SpriteShrinkError::Cancelled`. The
/// first error that isn't a cancellation is returned, or a cancellation if
/// that's all there was.
fn run_jobs<T, F>(
    order: &[usize],
    workers: usize,
    job: F,
) -> Result<Vec<(usize, T)>, SpriteShrinkError>
where
    F: Fn(usize, &AtomicBool) -> Result<T, SpriteShrinkError> + Sync,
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
    let mut cancelled = None;
    for outcome in outcomes {
        match outcome {
            Ok(Ok(done)) => results.extend(done),
            Ok(Err(error)) if error.is_cancelled() => cancelled = Some(error),
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                return Err(ProcessingError::ThreadPanic(
                    "A worker thread panicked.".to_string(),
                )
                .into());
            }
        }
    }
    match cancelled {
        Some(error) => Err(error),
        None => Ok(results),
    }
}

/// Reads one input through the host's read callback, for the chunker.
/// Keeps the callback's error, which `Read` can only report as an
/// `io::Error`.
struct InputReader<'a, R, E> {
    read: &'a R,
    input: usize,
    position: u64,
    end: u64,
    error: Option<E>,
}

impl<R, E> Read for InputReader<'_, R, E>
where
    R: Fn(usize, u64, &mut [u8]) -> Result<(), E>,
{
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.end - self.position;
        let length = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
        let Some(buf) = buf.get_mut(..length).filter(|buf| !buf.is_empty())
        else {
            return Ok(0);
        };
        match (self.read)(self.input, self.position, buf) {
            Ok(()) => {
                self.position += length as u64;
                Ok(length)
            }
            Err(error) => {
                self.error = Some(error);
                Err(io::Error::other("the input read callback failed"))
            }
        }
    }
}

impl<H, R, C, E> Shared<H, R, C>
where
    H: Hashable,
    R: Fn(usize, u64, &mut [u8]) -> Result<(), E>,
    C: Fn() -> bool,
    E: Error + IsCancelled + Send + Sync + 'static,
{
    /// Adds a chunk found at `location` to the store. The first copy of a
    /// hash is kept; in `Source` mode the location kept is the lowest, so
    /// it doesn't depend on which thread got there first. Returns whether
    /// the hash was new.
    fn insert(&self, hash: H, data: Vec<u8>, location: Location) -> bool {
        /*Most repeats are already stored, and a lookup takes only a shared
        lock on the map's shard, where `entry` takes it exclusively. Each
        lookup's guard is gone before `entry` locks the same shard.*/
        let stored = match &self.store {
            Store::Memory(map) => map.contains_key(&hash),
            Store::Source(map) => {
                map.get(&hash).is_some_and(|stored| location >= *stored)
            }
        };
        if stored {
            return false;
        }
        match &self.store {
            Store::Memory(map) => match map.entry(hash) {
                Entry::Vacant(entry) => {
                    entry.insert(data);
                    true
                }
                Entry::Occupied(_) => false,
            },
            Store::Source(map) => match map.entry(hash) {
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

    /// An error for a chunk the store doesn't hold, which chunking put
    /// there for every hash a manifest names.
    fn missing(hash: H) -> SpriteShrinkError {
        ProcessingError::InternalError(format!(
            "chunk {hash:?} is missing from the chunk store"
        ))
        .into()
    }

    /// Where the chunk `hash` was first found.
    fn location(
        map: &DashMap<H, Location, ChunkHasher>,
        hash: H,
    ) -> Result<Location, SpriteShrinkError> {
        map.get(&hash)
            .map(|location| *location)
            .ok_or_else(|| Self::missing(hash))
    }

    /// Reads the chunks at `chunks`' locations back from their inputs,
    /// checks each still has its hash, and calls `visit` with each one's
    /// bytes, in order. Chunks that lie end to end in one input are read
    /// in one call, up to [`MAX_MERGED_READ`] bytes; chunks laid out in
    /// first-use order mostly do. `buf` holds one read.
    fn read_back(
        &self,
        chunks: &[(H, Location)],
        buf: &mut Vec<u8>,
        mut visit: impl FnMut(&[u8]),
    ) -> Result<(), SpriteShrinkError> {
        let mut rest = chunks;
        while let Some(&(_, first)) = rest.first() {
            let mut run = 1;
            let mut run_length = u64::from(first.length);
            for &(_, next) in rest.iter().skip(1) {
                let next_length = u64::from(next.length);
                if next.input != first.input
                    || next.offset != first.offset + run_length
                    || run_length + next_length > MAX_MERGED_READ
                {
                    break;
                }
                run += 1;
                run_length += next_length;
            }
            let (run_chunks, after) = rest.split_at(run);
            rest = after;

            /*A run is at most MAX_MERGED_READ bytes, or one chunk of at
            most 16 MiB.*/
            let run_length = usize::try_from(run_length).map_err(|error| {
                ProcessingError::InternalError(format!(
                    "a {run_length}-byte read doesn't fit in memory: {error}"
                ))
            })?;
            buf.resize(run_length, 0);
            (self.read)(first.input, first.offset, buf)
                .map_err(callback_error)?;

            let mut bytes_left: &[u8] = buf;
            for &(hash, location) in run_chunks {
                let Some((bytes, after)) =
                    bytes_left.split_at_checked(location.length as usize)
                else {
                    return Err(ProcessingError::InternalError(
                        "a merged read is shorter than its chunks".to_string(),
                    )
                    .into());
                };
                bytes_left = after;
                if H::from_bytes_with_seed(bytes) != hash {
                    let name = self
                        .inputs
                        .get(location.input)
                        .map_or_else(String::new, |input| input.name.clone());
                    return Err(ProcessingError::InputChanged(name).into());
                }
                visit(bytes);
            }
        }
        Ok(())
    }

    /// The bytes of each chunk in `hashes`, in order, for the compressor.
    fn get_chunks(
        &self,
        hashes: &[H],
    ) -> Result<Vec<Vec<u8>>, SpriteShrinkError> {
        if (self.cancelled)() {
            return Err(SpriteShrinkError::Cancelled);
        }
        match &self.store {
            Store::Memory(map) => hashes
                .iter()
                .map(|&hash| {
                    map.get(&hash)
                        .map(|chunk| chunk.clone())
                        .ok_or_else(|| Self::missing(hash))
                })
                .collect(),
            Store::Source(map) => {
                let located = hashes
                    .iter()
                    .map(|&hash| Ok((hash, Self::location(map, hash)?)))
                    .collect::<Result<Vec<_>, SpriteShrinkError>>()?;
                let mut chunks = Vec::with_capacity(hashes.len());
                let mut buf = Vec::new();
                self.read_back(&located, &mut buf, |bytes| {
                    chunks.push(bytes.to_vec());
                })?;
                Ok(chunks)
            }
        }
    }

    /// Feeds the chunks of `manifest` to `hasher`, in order, and reports
    /// their lengths to `progress` in steps. `stop` is set when another
    /// file has failed.
    fn hash_file(
        &self,
        manifest: &FileManifestParent<H>,
        hasher: &mut Xxh3,
        stop: &AtomicBool,
        progress: &(impl Fn(u64) + Sync),
    ) -> Result<(), SpriteShrinkError> {
        let mut unreported = 0_u64;
        let mut buf = Vec::new();
        let mut located = Vec::with_capacity(VERIFY_BATCH);

        for batch in manifest.chunk_metadata.chunks(VERIFY_BATCH) {
            if (self.cancelled)() || stop.load(Ordering::Relaxed) {
                return Err(SpriteShrinkError::Cancelled);
            }
            match &self.store {
                Store::Memory(map) => {
                    for chunk in batch {
                        let stored = map
                            .get(&chunk.hash)
                            .ok_or_else(|| Self::missing(chunk.hash))?;
                        hasher.update(&stored);
                    }
                }
                Store::Source(map) => {
                    located.clear();
                    for chunk in batch {
                        located.push((
                            chunk.hash,
                            Self::location(map, chunk.hash)?,
                        ));
                    }
                    self.read_back(&located, &mut buf, |bytes| {
                        hasher.update(bytes);
                    })?;
                }
            }
            unreported +=
                batch.iter().map(|chunk| u64::from(chunk.length)).sum::<u64>();
            if unreported >= PROGRESS_STEP {
                progress(unreported);
                unreported = 0;
            }
        }
        if unreported > 0 {
            progress(unreported);
        }
        Ok(())
    }

    /// Splits input `input` into chunks, adds them to the store, and
    /// returns its manifest and XXH3-128 hash. `stop` is set when another file
    /// has failed.
    fn chunk_file(
        &self,
        input: usize,
        (min_size, avg_size, max_size): (u32, u32, u32),
        stop: &AtomicBool,
        unique_size: &AtomicU64,
        progress: &(impl Fn(u64) + Sync),
    ) -> Result<(FileManifestParent<H>, u128), SpriteShrinkError> {
        let size = self.inputs.get(input).map_or(0, |file| file.size);
        /*The chunker asks for the bytes it has just used, often one chunk's
        worth, so the input is read in larger pieces under it. The cuts
        depend only on the bytes, not on how they're read.*/
        let mut reader = BufReader::with_capacity(
            CHUNKING_READ_SIZE,
            InputReader {
                read: &self.read,
                input,
                position: 0,
                end: size,
                error: None,
            },
        );
        let mut hasher = Xxh3::new();
        let mut chunk_metadata = Vec::new();
        let mut failure = None;
        let mut new_bytes = 0_u64;
        let mut unreported = 0_u64;

        /*The chunker borrows the reader, so an error is kept and looked at
        once the chunker is gone.*/
        let chunker = StreamCDC::with_level_and_seed(
            &mut reader,
            min_size,
            avg_size,
            max_size,
            Normalization::Level0,
            SS_SEED,
        );
        for result in chunker {
            if (self.cancelled)() || stop.load(Ordering::Relaxed) {
                return Err(SpriteShrinkError::Cancelled);
            }
            let chunk = match result {
                Ok(chunk) => chunk,
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            };
            /*A chunk is at most four times the largest window, 16 MiB.*/
            let length = u32::try_from(chunk.length).map_err(|error| {
                ProcessingError::InternalError(format!(
                    "a {}-byte chunk is longer than any window allows: {error}",
                    chunk.length
                ))
            })?;
            hasher.update(&chunk.data);
            let hash = H::from_bytes_with_seed(&chunk.data);
            let location = Location { input, offset: chunk.offset, length };
            if self.insert(hash, chunk.data, location) {
                new_bytes += u64::from(length);
            }
            chunk_metadata.push(SSAChunkMeta {
                hash,
                offset: chunk.offset,
                length,
            });
            unreported += u64::from(length);
            if unreported >= PROGRESS_STEP {
                progress(unreported);
                unreported = 0;
            }
        }
        if unreported > 0 {
            progress(unreported);
        }

        if let Some(error) = failure {
            return Err(match reader.get_mut().error.take() {
                Some(error) => callback_error(error),
                None => SpriteShrinkError::Io(io::Error::other(error)),
            });
        }

        unique_size.fetch_add(new_bytes, Ordering::Relaxed);
        let manifest = FileManifestParent {
            chunk_count: chunk_metadata.len() as u64,
            chunk_metadata,
        };
        Ok((manifest, hasher.digest128()))
    }
}

/// Splits every input into content-defined chunks and keeps each unique
/// chunk until it's compressed.
///
/// Each file is read once from start to end through `read`, on up to
/// `options.worker_threads` threads at once, and its XXH3-128 hash is taken on
/// the way for [`ChunkedFiles::verify`].
///
/// # Arguments
///
/// * `inputs`: The files, in any order; the archive lists them by name.
/// * `read`: Fills the buffer it's given with the bytes of input `index`
///   starting at `offset`, all of them, or returns an error. Called from
///   several threads at once, so it must use positioned reads, not a
///   shared position. In [`ChunkStorage::Source`] mode it's called again
///   until compression finishes. An error whose `is_cancelled` is true
///   stops the run as a cancellation.
/// * `cancelled`: Returns true to stop the run. Checked between chunks,
///   until compression finishes.
/// * `options`: The window size, threads and storage.
/// * `progress`: Called with the length of each chunk as it's cut, from
///   several threads at once.
///
/// # Errors
///
/// - `ProcessingError::InvalidWindowSize` for a window size outside
///   [`MIN_WINDOW_SIZE`] to [`MAX_WINDOW_SIZE`].
/// - `ParsingError::InvalidEntryName` for a name that fails
///   [`check_entry_name`], which readers would refuse.
/// - `ProcessingError::DuplicateInputName` if two inputs have one name.
/// - `SpriteShrinkError::External` for an error from `read`.
/// - `SpriteShrinkError::Cancelled` if `cancelled` returns true, or `read`
///   reports a cancellation.
///
/// [`MIN_WINDOW_SIZE`]: crate::MIN_WINDOW_SIZE
/// [`MAX_WINDOW_SIZE`]: crate::MAX_WINDOW_SIZE
/// [`check_entry_name`]: crate::check_entry_name
pub fn chunk_files<H, R, C, E, P>(
    inputs: Vec<InputFile>,
    read: R,
    cancelled: C,
    options: ChunkOptions,
    progress: P,
) -> Result<ChunkedFiles<H, R, C>, SpriteShrinkError>
where
    H: Hashable + Ord,
    R: Fn(usize, u64, &mut [u8]) -> Result<(), E> + Send + Sync + 'static,
    C: Fn() -> bool + Send + Sync + 'static,
    E: Error + IsCancelled + Send + Sync + 'static,
    P: Fn(u64) + Sync,
{
    let sizes = chunker_sizes(options.window_size)?;

    /*The names are checked before anything is read: the prefix is built
    from them after compressing, and readers refuse a name that fails
    check_entry_name.*/
    let mut names = HashSet::with_capacity(inputs.len());
    for input in &inputs {
        check_entry_name(&input.name)?;
        if !names.insert(&input.name) {
            return Err(ProcessingError::DuplicateInputName(
                input.name.clone(),
            )
            .into());
        }
    }

    let store = match options.storage {
        ChunkStorage::Memory => {
            Store::Memory(DashMap::with_hasher(ChunkHasher::default()))
        }
        ChunkStorage::Source => {
            Store::Source(DashMap::with_hasher(ChunkHasher::default()))
        }
    };
    let shared = Shared { inputs, read, cancelled, store };
    let unique_size = AtomicU64::new(0);

    /*The largest files start first.*/
    let mut order: Vec<usize> = (0..shared.inputs.len()).collect();
    order.sort_by_key(|&input| {
        std::cmp::Reverse(shared.inputs.get(input).map_or(0, |file| file.size))
    });
    let mut chunked = run_jobs(
        &order,
        worker_count(options.worker_threads),
        |input, stop| {
            shared.chunk_file(input, sizes, stop, &unique_size, &progress)
        },
    )?;

    /*Sorted by name, the order serialize_manifests puts the manifests in,
    so each file's hash lines up with its table of contents entry. Names
    are unique, so the order is the same whichever sort does it.*/
    chunked.sort_unstable_by(|(a, _), (b, _)| {
        let name =
            |input: &usize| shared.inputs.get(*input).map(|file| &file.name);
        name(a).cmp(&name(b))
    });
    let mut file_hashes = Vec::with_capacity(chunked.len());
    let mut manifests = Vec::with_capacity(chunked.len());
    for (input, (manifest, file_hash)) in chunked {
        let name = shared
            .inputs
            .get(input)
            .map_or_else(String::new, |file| file.name.clone());
        file_hashes.push(file_hash);
        manifests.push((name, manifest));
    }
    let mut serialized = serialize_manifests(manifests);
    let sorted_hashes = std::mem::take(&mut serialized.sorted_hashes);

    Ok(ChunkedFiles {
        shared: Arc::new(shared),
        serialized,
        file_hashes,
        estimator: SizeEstimator::new(sorted_hashes, unique_size.into_inner()),
        metadata_len: OnceLock::new(),
    })
}

impl<H, R, C, E> ChunkedFiles<H, R, C>
where
    H: Hashable + Display + Ord + Encode,
    R: Fn(usize, u64, &mut [u8]) -> Result<(), E> + Send + Sync + 'static,
    C: Fn() -> bool + Send + Sync + 'static,
    E: Error + IsCancelled + Send + Sync + 'static,
{
    /// The total size in bytes of the unique chunks.
    #[must_use]
    pub fn unique_size(&self) -> u64 {
        self.estimator.total_data_size()
    }

    /// The table of contents, sorted by file name.
    #[must_use]
    pub fn toc(&self) -> &[SSMCTocEntry] {
        &self.serialized.archive_toc
    }

    /// A read callback for the compressor, which owns what it uses. Its
    /// errors are kept in `kept`.
    fn chunk_fetcher(
        shared: Arc<Shared<H, R, C>>,
        kept: &Arc<StoreError>,
    ) -> impl Fn(&[H]) -> Result<Vec<Vec<u8>>, SpriteShrinkError>
    + Send
    + Sync
    + 'static {
        let kept = Arc::clone(kept);
        move |hashes: &[H]| {
            shared.get_chunks(hashes).map_err(|error| kept.keep(error))
        }
    }

    /// Estimates the archive's size with a dictionary of `dictionary_size`
    /// bytes, for choosing a window or dictionary size: it trains a
    /// dictionary and compresses every chunk on `worker_threads` threads at
    /// `compression_level`, capped at 7, keeping only the sizes. Level 7
    /// ranks sizes much as higher levels do, for less time.
    ///
    /// The estimate is of the whole archive: the dictionary, the compressed
    /// chunks, the chunk index and the rest of the prefix (the manifests
    /// grow with the number of chunks, so small windows need them counted).
    /// See [`SizeEstimator::estimate`] for how the dictionary is trained.
    /// Its training sample is kept until [`ChunkedFiles::compress`], and
    /// reused by trials whose dictionary sizes take the same one.
    ///
    /// # Errors
    ///
    /// - `ProcessingError::InvalidDictionarySize` if `dictionary_size` is
    ///   more than [`MAX_DICTIONARY_SIZE`](crate::MAX_DICTIONARY_SIZE).
    /// - `ProcessingError::SampleGeneration` or `ArchiveError` variants if
    ///   sampling or compressing fails.
    /// - `ProcessingError::InputChanged` in [`ChunkStorage::Source`] mode.
    /// - `SpriteShrinkError::External` for an error from the read callback.
    /// - `SpriteShrinkError::Cancelled` if the run was cancelled.
    pub fn test_compression(
        &self,
        compression_level: i32,
        dictionary_size: u64,
        worker_threads: usize,
    ) -> Result<u64, SpriteShrinkError> {
        let kept = Arc::new(StoreError::default());
        let estimate = self
            .estimator
            .estimate(
                dictionary_size,
                compression_level,
                worker_threads,
                Self::chunk_fetcher(Arc::clone(&self.shared), &kept),
            )
            .map_err(|error| StoreError::restore(kept, error))?;
        let metadata = *self.metadata_len.get_or_init(|| {
            ssmc_metadata_len(
                &self.serialized.archive_toc,
                &self.serialized.ser_file_manifest,
            )
        });
        Ok(estimate.total() + metadata)
    }

    /// Rebuilds every file from the stored chunks and checks it against the
    /// XXH3-128 hash taken while it was chunked, on up to `worker_threads`
    /// threads (`0` uses the available parallelism). Two different chunks
    /// with one hash would make a file rebuild wrong, so this stops a
    /// collision from reaching the archive.
    ///
    /// `progress` is called with the length of each chunk checked, from
    /// several threads at once.
    ///
    /// # Errors
    ///
    /// - `ProcessingError::HashMismatchError` naming a file that doesn't
    ///   rebuild.
    /// - `ProcessingError::InputChanged` in [`ChunkStorage::Source`] mode.
    /// - `SpriteShrinkError::External` for an error from the read callback.
    /// - `SpriteShrinkError::Cancelled` if the run was cancelled.
    pub fn verify(
        &self,
        worker_threads: usize,
        progress: impl Fn(u64) + Sync,
    ) -> Result<(), SpriteShrinkError> {
        let shared = &*self.shared;
        let manifests = &self.serialized.ser_file_manifest;

        /*The largest files start first.*/
        let mut order: Vec<usize> = (0..manifests.len()).collect();
        order.sort_by_key(|&file| {
            std::cmp::Reverse(
                self.serialized
                    .archive_toc
                    .get(file)
                    .map_or(0, |entry| entry.uncompressed_size),
            )
        });

        run_jobs(&order, worker_count(worker_threads), |file, stop| {
            let manifest = manifests.get(file).ok_or_else(|| {
                ProcessingError::InternalError(format!("no manifest {file}"))
            })?;
            let mut hasher = Xxh3::new();
            shared.hash_file(manifest, &mut hasher, stop, &progress)?;

            let rebuilt = hasher.digest128();
            if self.file_hashes.get(file) == Some(&rebuilt) {
                Ok(())
            } else {
                let name = self
                    .serialized
                    .archive_toc
                    .get(file)
                    .map_or_else(String::new, |entry| entry.filename.clone());
                Err(ProcessingError::HashMismatchError(name).into())
            }
        })?;
        Ok(())
    }

    /// Trains the dictionary, compresses every unique chunk, and returns
    /// the archive's prefix: every byte before the compressed data, which
    /// is passed to `write` in order. The archive is the prefix followed by
    /// everything `write` was given.
    ///
    /// `progress` gets the compressor's [`Progress`] reports.
    ///
    /// # Errors
    ///
    /// - The compressor's errors, as [`ArchiveBuilder::build`], including
    ///   `ProcessingError::InvalidDictionarySize`; an error from `write`
    ///   comes back as `ArchiveError::External` with its message.
    /// - `ProcessingError::InputChanged` in [`ChunkStorage::Source`] mode.
    /// - `SpriteShrinkError::External` for an error from the read callback.
    /// - `SpriteShrinkError::Cancelled` if the run was cancelled or `write`
    ///   reports a cancellation.
    /// - [`build_ssmc_prefix`]'s errors.
    pub fn compress<W, WE, P>(
        self,
        options: CompressOptions,
        mut write: W,
        progress: P,
    ) -> Result<CompressedArchive, SpriteShrinkError>
    where
        W: FnMut(&[u8]) -> Result<(), WE>,
        WE: Error + IsCancelled + Send + Sync + 'static,
        P: Fn(Progress) + Send + Sync + 'static,
    {
        let Self { shared, serialized, file_hashes, estimator, metadata_len } =
            self;
        drop(file_hashes);
        drop(metadata_len);
        let unique_size = estimator.total_data_size();
        /*Frees the trials' sample.*/
        let sorted_hashes = estimator.into_hashes();
        /*The closure owns the only handle on the chunk store, so the store
        is freed when the build finishes, before the prefix is built.*/
        let kept = Arc::new(StoreError::default());
        let fetch = Self::chunk_fetcher(shared, &kept);
        /*Its `sorted_hashes` is empty: the order was moved into the
        estimator.*/
        let SerializedData { ser_file_manifest, archive_toc, .. } = serialized;

        /*The hash list is moved in, so the builder frees it when the build
        finishes.*/
        let mut builder = ArchiveBuilder::new(
            sorted_hashes,
            unique_size,
            fetch,
            |data: &[u8]| write(data).map_err(callback_error),
        );
        builder
            .compression_level(options.compression_level)
            .dictionary_size(options.dictionary_size)
            .dictionary_training(options.dictionary_training)
            .worker_threads(options.worker_threads);
        let comp = builder
            .with_progress(progress)
            .build()
            .map_err(|error| StoreError::restore(kept, error))?;

        let prefix = build_ssmc_prefix(
            &archive_toc,
            &ser_file_manifest,
            &comp,
            options.hash_type,
        )?;
        Ok(CompressedArchive { prefix, dictionary_size: comp.dictionary_size })
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use sprite_shrink_test_support::tiled_bytes;

    use super::*;

    /// `len` bytes that don't repeat, so they cut into many chunks.
    fn noise(len: usize) -> Vec<u8> {
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect()
    }

    fn options(storage: ChunkStorage) -> ChunkOptions {
        ChunkOptions { window_size: 1024, worker_threads: 2, storage }
    }

    /// A read callback, boxed so [`chunked_then_changed`] can name it.
    type BoxedRead = Box<
        dyn Fn(usize, u64, &mut [u8]) -> Result<(), SpriteShrinkError>
            + Send
            + Sync,
    >;

    /// One input chunked from source, which then reads back different.
    fn chunked_then_changed() -> ChunkedFiles<u64, BoxedRead, fn() -> bool> {
        let data = Arc::new(noise(64 * 1024));
        let changed = Arc::new(AtomicBool::new(false));
        let read: BoxedRead = {
            let changed = Arc::clone(&changed);
            Box::new(move |_: usize, offset: u64, buf: &mut [u8]| {
                let start = usize::try_from(offset).unwrap();
                buf.copy_from_slice(&data[start..start + buf.len()]);
                if changed.load(Ordering::Relaxed) {
                    buf[0] ^= 1;
                }
                Ok(())
            })
        };
        let input = InputFile { name: "a.bin".to_string(), size: 64 * 1024 };
        let chunked = chunk_files::<u64, _, _, _, _>(
            vec![input],
            read,
            (|| false) as fn() -> bool,
            options(ChunkStorage::Source),
            |_| {},
        )
        .unwrap();
        changed.store(true, Ordering::Relaxed);
        chunked
    }

    fn assert_input_changed(error: &SpriteShrinkError) {
        assert!(
            matches!(
                error,
                SpriteShrinkError::Processing(ProcessingError::InputChanged(name))
                    if name == "a.bin"
            ),
            "{error:?}"
        );
    }

    #[test]
    fn an_input_that_changes_after_chunking_is_reported() {
        assert_input_changed(
            &chunked_then_changed().verify(1, |_| {}).unwrap_err(),
        );
    }

    /*The compressor passes on a read error as its message only, so this
    checks the chunk store's own error gets back to the caller.*/
    #[test]
    #[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
    fn an_input_that_changes_is_reported_when_compressing_too() {
        let chunked = chunked_then_changed();
        assert_input_changed(
            &chunked.test_compression(1, 1024, 1).unwrap_err(),
        );

        let options = CompressOptions {
            compression_level: 1,
            dictionary_size: 1024,
            dictionary_training: DictionaryTraining::Fast,
            worker_threads: 1,
            hash_type: crate::HASH_TYPE_XXH3_64,
        };
        let write = |_: &[u8]| Ok::<_, SpriteShrinkError>(());
        assert_input_changed(
            &chunked.compress(options, write, |_| {}).unwrap_err(),
        );
    }

    /*The estimate used to leave out the manifests and chunk index, which
    grow with the number of chunks, so auto-tune picked the smallest window
    on large sets. At a level the estimate doesn't cap, with the sample it
    takes, it trains the same dictionary as compressing does, so it should
    come to the archive's size exactly.*/
    #[test]
    #[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
    fn the_estimate_is_the_archive_size() {
        let files: Vec<Vec<u8>> = (0..4)
            .map(|seed| tiled_bytes(0x5EED_7700 + seed, 96 * 1024))
            .collect();
        let inputs = files
            .iter()
            .enumerate()
            .map(|(i, data)| InputFile {
                name: format!("{i}.bin"),
                size: data.len() as u64,
            })
            .collect();
        let read = move |input: usize, offset: u64, buf: &mut [u8]| {
            let start = usize::try_from(offset).unwrap();
            buf.copy_from_slice(&files[input][start..start + buf.len()]);
            Ok::<_, SpriteShrinkError>(())
        };
        let chunked = chunk_files::<u64, _, _, _, _>(
            inputs,
            read,
            || false,
            ChunkOptions {
                window_size: 512,
                worker_threads: 2,
                storage: ChunkStorage::Memory,
            },
            |_| {},
        )
        .unwrap();

        let estimate = chunked.test_compression(3, 4096, 2).unwrap();

        let mut written = 0_u64;
        let options = CompressOptions {
            compression_level: 3,
            dictionary_size: 4096,
            dictionary_training: DictionaryTraining::Fast,
            worker_threads: 2,
            hash_type: crate::HASH_TYPE_XXH3_64,
        };
        let write = |chunk: &[u8]| {
            written += chunk.len() as u64;
            Ok::<_, SpriteShrinkError>(())
        };
        let compressed = chunked.compress(options, write, |_| {}).unwrap();
        assert!(compressed.dictionary_size > 0, "no dictionary trained");
        assert_eq!(estimate, compressed.prefix.len() as u64 + written);
    }

    /// Trials with dictionary sizes that take the same sample reuse it
    /// instead of reading the chunks again; one that needs another sample
    /// reads it.
    #[test]
    #[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
    fn trials_with_the_same_sample_read_it_once() {
        let data = Arc::new(noise(64 * 1024));
        let bytes_read = Arc::new(AtomicU64::new(0));
        let read = {
            let bytes_read = Arc::clone(&bytes_read);
            move |_: usize, offset: u64, buf: &mut [u8]| {
                let start = usize::try_from(offset).unwrap();
                buf.copy_from_slice(&data[start..start + buf.len()]);
                bytes_read.fetch_add(buf.len() as u64, Ordering::Relaxed);
                Ok::<_, SpriteShrinkError>(())
            }
        };
        let input = InputFile { name: "a.bin".to_string(), size: 64 * 1024 };
        let chunked = chunk_files::<u64, _, _, _, _>(
            vec![input],
            read,
            || false,
            options(ChunkStorage::Source),
            |_| {},
        )
        .unwrap();
        let trial = |dictionary_size| {
            bytes_read.store(0, Ordering::Relaxed);
            chunked.test_compression(1, dictionary_size, 1).unwrap();
            bytes_read.load(Ordering::Relaxed)
        };

        // The sample is every chunk here, so a trial that reads it reads
        // the data twice, once to sample and once to compress.
        let first = trial(8 * 1024);
        assert_eq!(first, 2 * 64 * 1024);
        assert_eq!(trial(128 * 1024), 64 * 1024, "16 MiB sample reused");
        assert_eq!(trial(256 * 1024), first, "32 MiB sample read");
    }

    /// `data` chunked by `chunk_files` as one file, read back from source.
    fn manifest_of<H: Hashable + Ord>(
        data: Vec<u8>,
        window_size: u64,
    ) -> FileManifestParent<H> {
        let input =
            InputFile { name: "a.bin".to_string(), size: data.len() as u64 };
        let read = move |_: usize, offset: u64, buf: &mut [u8]| {
            let start = usize::try_from(offset).unwrap();
            buf.copy_from_slice(&data[start..start + buf.len()]);
            Ok::<_, SpriteShrinkError>(())
        };
        let options = ChunkOptions {
            window_size,
            worker_threads: 1,
            storage: ChunkStorage::Source,
        };
        let chunked = chunk_files::<H, _, _, _, _>(
            vec![input],
            read,
            || false,
            options,
            |_| {},
        )
        .unwrap();
        chunked.serialized.ser_file_manifest.into_iter().next().unwrap()
    }

    /// Pseudo-random bytes from a fixed-seed xorshift generator.
    fn test_bytes(len: usize) -> Vec<u8> {
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_be_bytes()[0]
            })
            .collect()
    }

    // Archives store these cuts, and new data only deduplicates against an
    // existing archive if it's cut the same way. A failure here after a
    // dependency upgrade means FastCDC changed its output.
    #[test]
    fn chunk_boundaries_are_pinned() {
        let manifest = manifest_of::<u64>(test_bytes(16 * 1024), 1024);
        let lengths: Vec<u32> =
            manifest.chunk_metadata.iter().map(|chunk| chunk.length).collect();

        assert_eq!(
            lengths,
            [
                464, 725, 1078, 886, 654, 2545, 1000, 1182, 1058, 2618, 1254,
                333, 675, 318, 1594
            ]
        );
    }

    /// Checks that `manifest`'s chunks tile `data` in order, within the
    /// window's size bounds, and that each hashes its bytes.
    fn assert_chunks_tile_the_file<H: Hashable>(
        data: &[u8],
        manifest: &FileManifestParent<H>,
        window_size: u64,
    ) -> Result<(), TestCaseError> {
        let (min_size, _, max_size) = chunker_sizes(window_size)
            .map_err(|err| TestCaseError::fail(err.to_string()))?;
        // FastCDC tests two bytes per step from `min_size / 2 * 2`, so an
        // odd minimum can give a chunk one byte shorter.
        let min_size = min_size / 2 * 2;

        let chunks = &manifest.chunk_metadata;
        prop_assert_eq!(manifest.chunk_count, chunks.len() as u64);
        let mut offset = 0_u64;
        for (index, chunk) in chunks.iter().enumerate() {
            prop_assert_eq!(chunk.offset, offset);
            prop_assert!(chunk.length <= max_size, "{chunk:?}");
            // Only the last chunk may end short, at the end of the file.
            if index + 1 < chunks.len() {
                prop_assert!(chunk.length >= min_size, "{chunk:?}");
            }
            let start = usize::try_from(chunk.offset)
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let bytes = &data[start..start + chunk.length as usize];
            prop_assert_eq!(chunk.hash, H::from_bytes_with_seed(bytes));
            offset += u64::from(chunk.length);
        }
        prop_assert_eq!(offset, data.len() as u64);
        Ok(())
    }

    proptest! {
        #[test]
        fn chunks_tile_the_file_and_hash_their_bytes(
            seed in 1..=u64::MAX,
            len in 1..=64 * 1024_usize,
            window_size in crate::MIN_WINDOW_SIZE..=8 * 1024,
        ) {
            let data = tiled_bytes(seed, len);
            let manifest = manifest_of::<u64>(data.clone(), window_size);
            assert_chunks_tile_the_file(&data, &manifest, window_size)?;
            let manifest = manifest_of::<u128>(data.clone(), window_size);
            assert_chunks_tile_the_file(&data, &manifest, window_size)?;
        }
    }

    #[test]
    fn two_inputs_with_one_name_are_refused() {
        let inputs = vec![
            InputFile { name: "a.bin".to_string(), size: 0 },
            InputFile { name: "a.bin".to_string(), size: 0 },
        ];
        let error = chunk_files::<u64, _, _, _, _>(
            inputs,
            |_, _, _: &mut [u8]| Ok::<_, SpriteShrinkError>(()),
            || false,
            options(ChunkStorage::Memory),
            |_| {},
        )
        .unwrap_err();
        assert!(
            matches!(
                &error,
                SpriteShrinkError::Processing(ProcessingError::DuplicateInputName(name))
                    if name == "a.bin"
            ),
            "{error:?}"
        );
    }
}
