//! Chunk hashing and sizes, dictionary training, compression estimates,
//! and planning reads within a file from its manifest.
//!
//! Files are split into chunks by [`chunk_files`](crate::chunk_files).

use std::{
    ffi::c_void,
    fmt::{Debug, Display},
    sync::{Arc, Mutex, PoisonError},
};

use bitcode::encode;
use fastcdc::v2020::{AVERAGE_MAX, AVERAGE_MIN};
use thiserror::Error;
use xxhash_rust::xxh3::{xxh3_64_with_seed, xxh3_128_with_seed};
use zstd_sys::{self, ZDICT_params_t};

use crate::{
    archive::compress_chunks,
    lib_error_handling::{IsCancelled, SpriteShrinkError},
    lib_structs::{HashType, SeekMetadata},
    parsing::{SS_SEED, CheckedManifest},
};

#[derive(Error, Debug)]
pub enum ProcessingError {
    #[error("Failed to generate dictionary samples: {0}")]
    SampleGeneration(String),

    #[error("Verification failed for file: {0}")]
    HashMismatchError(String),

    #[error("An internal logic error occurred: {0}")]
    InternalError(String),

    #[error("Dictionary creation failed: {0}")]
    DictionaryError(String),

    #[error("Seek request is outside the file bounds: {0}")]
    SeekOutOfBounds(String),

    #[error(
        "Window size {0} is outside the supported range of {min} to {max} \
         bytes",
        min = MIN_WINDOW_SIZE,
        max = MAX_WINDOW_SIZE
    )]
    InvalidWindowSize(u64),

    #[error(
        "Dictionary size {0} is more than this build supports (at most \
         {max} bytes)",
        max = MAX_DICTIONARY_SIZE
    )]
    InvalidDictionarySize(u64),

    #[error("File Verification failed: {0}")]
    VerificationError(String),

    #[error("A thread panic occurred: {0}")]
    ThreadPanic(String),

    #[error("An error occurred in an external callback: {0}")]
    External(String),

    #[error("Two inputs are named {0}")]
    DuplicateInputName(String),

    #[error("{0} changed while it was being compressed")]
    InputChanged(String),

    #[error("Operation cancelled by user.")]
    Cancelled,
}

/// The smallest window size, in bytes, that the chunker accepts.
///
/// The chunker cuts chunks between a quarter of the window size and four
/// times it. `FastCDC`'s limits on those three sizes all reduce to its limits
/// on the average size, which is the window size itself.
// Written out rather than derived from fastcdc's `AVERAGE_MIN`, which
// cbindgen would copy into the C header, where it isn't defined. A unit test
// checks it against fastcdc.
pub const MIN_WINDOW_SIZE: u64 = 256;

/// The largest window size, in bytes, that the chunker accepts, 4 MiB. See
/// [`MIN_WINDOW_SIZE`].
// Written out for the same reason, from `AVERAGE_MAX`.
pub const MAX_WINDOW_SIZE: u64 = 4 * 1024 * 1024;

/// The longest chunk, in bytes, the chunker can cut: four times
/// [`MAX_WINDOW_SIZE`], or 16 MiB. No valid archive holds a longer chunk,
/// so decompression never decodes past it.
// Written out rather than derived from `AVERAGE_MAX`, which cbindgen would
// copy into the C header, where it isn't defined. A unit test checks it
// against the chunker.
pub const MAX_CHUNK_LEN: usize = 16 * 1024 * 1024;

/// The most sample data, in bytes, that dictionary training is given, set
/// to prevent an overflow in the zstd library.
const MAX_SAMPLES_SIZE: u64 = 4 * 1024 * 1024 * 1024;

/// The largest dictionary size, in bytes, that compressing accepts: 4 GiB,
/// the most sample data training is given. A dictionary is built from the
/// samples, so a larger size can't train a larger dictionary, and it would
/// only reserve more memory. On a 32-bit target, the limit is also what
/// fits in a `usize`.
// Written out rather than as `MAX_SAMPLES_SIZE`, which cbindgen would copy
// into the C header, where it isn't defined. One literal, not
// `4 * 1024 * 1024 * 1024`: C would multiply that in `int` and overflow,
// where a literal takes a type it fits in.
pub const MAX_DICTIONARY_SIZE: u64 = 4_294_967_296;

const _: () = assert!(MAX_DICTIONARY_SIZE == MAX_SAMPLES_SIZE);

/// The smallest dictionary size, in bytes, that zstd trains a dictionary
/// of (`ZDICT_DICTSIZE_MIN`). Below it, compressing reads no samples and
/// builds the archive without a dictionary, so 0 asks for none.
pub const MIN_DICTIONARY_SIZE: u64 = 256;

/// The fewest sample bytes [`DictionaryTraining::Fast`] and
/// [`DictionaryTraining::Optimize`] train on, unless there's less unique
/// data than this, when all of it is used.
const MIN_SAMPLE_BUDGET: u64 = 16 * 1024 * 1024;

/// Sample bytes per dictionary byte for [`DictionaryTraining::Fast`] and
/// [`DictionaryTraining::Optimize`]. zstd fails to train a dictionary from
/// much less than this: 16 MiB of samples for a 1 MiB dictionary fails.
const SAMPLES_PER_DICTIONARY_BYTE: u64 = 128;

/// How the compression dictionary is trained: how much of the unique data
/// the trainer is given, and which zstd trainer runs.
///
/// Measured on a set of three CDs with 1 GiB of unique data and the
/// default 16 KiB dictionary: `Fast` trained in 0.5 s, `Full` in 33 s, for
/// archives within 0.05% of each other; `Optimize` took 32 s and made the
/// archive 0.5% smaller. With a 128 KiB or larger dictionary
/// `Full` was about 0.1% smaller than `Fast`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DictionaryTraining {
    /// zstd's default trainer on a sample of the unique data spread over
    /// all of it: 128 bytes per dictionary byte, at least 16 MiB. Memory
    /// for the samples stays small whatever the input's size.
    #[default]
    Fast,
    /// zstd's default trainer on every unique chunk, up to 4 GiB. Holds a
    /// copy of the unique data while training.
    Full,
    /// zstd's slower optimizing trainer (COVER) on the same sample as
    /// `Fast`. It needs several times the sample's size in memory.
    Optimize,
}

impl DictionaryTraining {
    /// The most sample bytes this level trains a dictionary of
    /// `dictionary_size` bytes on: none below [`MIN_DICTIONARY_SIZE`],
    /// where zstd can't train one.
    pub(crate) fn sample_limit(self, dictionary_size: u64) -> u64 {
        if dictionary_size < MIN_DICTIONARY_SIZE {
            return 0;
        }
        match self {
            Self::Full => MAX_SAMPLES_SIZE,
            Self::Fast | Self::Optimize => dictionary_size
                .saturating_mul(SAMPLES_PER_DICTIONARY_BYTE)
                .clamp(MIN_SAMPLE_BUDGET, MAX_SAMPLES_SIZE),
        }
    }
}

/// `dictionary_size` as a `usize`, the type zstd takes it in.
///
/// # Errors
///
/// `ProcessingError::InvalidDictionarySize` if it's more than
/// [`MAX_DICTIONARY_SIZE`] or doesn't fit in a `usize`.
pub(crate) fn dictionary_capacity(
    dictionary_size: u64,
) -> Result<usize, ProcessingError> {
    if dictionary_size > MAX_DICTIONARY_SIZE {
        return Err(ProcessingError::InvalidDictionarySize(dictionary_size));
    }
    usize::try_from(dictionary_size).map_err(|_too_large| {
        ProcessingError::InvalidDictionarySize(dictionary_size)
    })
}

/// The type of a chunk's hash: `u64` for [`HashType::Xxh3_64`] or `u128` for
/// [`HashType::Xxh3_128`].
///
/// Archives can't store any other type, so no other can implement this.
///
/// Don't rely on a `Hashable` type implementing `bitcode`'s traits. The
/// compiler accepts it, but it isn't part of this library's stable
/// interface.
pub trait Hashable:
    stored_hash::StoredHash
    + Copy
    + Debug
    + Display
    + Ord
    + std::hash::Hash
    + Send
    + Sync
    + 'static
{
    /// What the header of an archive with these hashes records.
    const HASH_TYPE: HashType;

    /// Hashes `bytes` with the library's seed.
    fn from_bytes_with_seed(bytes: &[u8]) -> Self;
}

/// Seals [`Hashable`]: it needs `StoredHash`, which is public but in a
/// private module, so no other crate can name it to implement it.
mod stored_hash {
    use bitcode::{DecodeOwned, Encode};

    /// A hash as archives encode it. Keeps `bitcode`, whose version may
    /// change, out of the bounds callers write.
    pub trait StoredHash: Encode + DecodeOwned {}
    impl StoredHash for u64 {}
    impl StoredHash for u128 {}
}

impl Hashable for u64 {
    const HASH_TYPE: HashType = HashType::Xxh3_64;

    fn from_bytes_with_seed(bytes: &[u8]) -> Self {
        xxh3_64_with_seed(bytes, SS_SEED)
    }
}

impl Hashable for u128 {
    const HASH_TYPE: HashType = HashType::Xxh3_128;

    fn from_bytes_with_seed(bytes: &[u8]) -> Self {
        xxh3_128_with_seed(bytes, SS_SEED)
    }
}

/// The minimum, average and maximum chunk sizes for `window_size`, as
/// `FastCDC` takes them.
///
/// # Errors
///
/// Returns `ProcessingError::InvalidWindowSize` if `window_size` is outside
/// [`MIN_WINDOW_SIZE`] to [`MAX_WINDOW_SIZE`]. `FastCDC` panics on sizes
/// outside its limits, and a window size above `u32::MAX` could otherwise
/// be truncated into the range and chunk with a different size than asked.
pub(crate) fn chunker_sizes(
    window_size: u64,
) -> Result<(u32, u32, u32), ProcessingError> {
    let avg_size = u32::try_from(window_size)
        .ok()
        .filter(|size| (AVERAGE_MIN..=AVERAGE_MAX).contains(size))
        .ok_or(ProcessingError::InvalidWindowSize(window_size))?;

    // At most 4 MiB, so four times it still fits in a u32.
    Ok((avg_size / 4, avg_size, avg_size * 4))
}

/// Generates a Zstandard compression dictionary from sample data and optimizes
/// the dictionary.
///
/// This function uses the `zstd-sys` crate to train a dictionary that can
/// improve compression ratios for similar data blocks. It can operate
/// in a multi-threaded fashion to speed up the dictionary generation
/// process on large sets of sample data. The COVER algorithm is used for
/// training, which is generally a good default.
///
/// # Arguments
///
/// * `samples_buffer`: A shared slice reference, that stores a continuous
///   array of bytes sampled from the input data.
/// * `max_dict_size`: The maximum desired size for the generated
///   dictionary in bytes. The actual size may be smaller.
/// * `workers`: The number of threads to utilize for dictionary
///   training. A value of 0 will let zstd decide.
/// * `compression_level`: The zstd compression level to target during
///   training. This should match the level used for compression.
///
/// # Returns
///
/// A `Result` which is:
/// - `Ok(Vec<u8>)` containing the generated dictionary data.
/// - `Err(ProcessingError::DictionaryError)` if `sample_sizes` doesn't add
///   up to the length of `samples_buffer`, or if the underlying zstd library
///   encounters an error during the dictionary training process, such as
///   when there are too few samples to train on.
pub fn gen_zstd_opt_dict(
    samples_buffer: &[u8],
    sample_sizes: &[usize],
    max_dict_size: usize,
    workers: usize,
    compression_level: i32,
) -> Result<Vec<u8>, ProcessingError> {
    /*zstd reads each sample at the sum of the sizes before it, so sizes
    that add up to more than the buffer would make it read past the end.*/
    let sizes_total = sample_sizes
        .iter()
        .try_fold(0_usize, |total, &size| total.checked_add(size));
    if sizes_total != Some(samples_buffer.len()) {
        return Err(ProcessingError::DictionaryError(format!(
            "the sample sizes don't add up to the {}-byte sample buffer",
            samples_buffer.len()
        )));
    }
    let Ok(sample_count) = u32::try_from(sample_sizes.len()) else {
        return Err(ProcessingError::DictionaryError(format!(
            "{} samples is more than zstd accepts",
            sample_sizes.len()
        )));
    };

    /*This buffer will store the dictionary to be returned.*/
    let mut dict_buffer: Vec<u8> = Vec::with_capacity(max_dict_size);

    /*Set and store the ZDICT parameters to be used by the cover algorithm.
    Any values marked as default are either not used by
    ZDICT_optimizeTrainFromBuffer_cover or is the default value that is
    used for the vast majority of applications.*/
    let z_params = ZDICT_params_t {
        compressionLevel: compression_level,
        notificationLevel: 0, //Default
        dictID: 0,            //Default
    };
    /*params is declared mutable as the function tunes values as it
    processes.*/
    let mut params = zstd_sys::ZDICT_cover_params_t {
        k: 0, //Dynamically set by below function.
        d: 0, //Dynamically set by below function.
        steps: 4,
        nbThreads: u32::try_from(workers).unwrap_or(u32::MAX),
        splitPoint: 0.0,            //Default
        shrinkDict: 0,              //Default, not used
        shrinkDictMaxRegression: 0, //Default, not used
        zParams: z_params,
    };

    //Run the C function with the defined paramters and prepared vectors.
    // SAFETY: `dict_buffer` has capacity for `max_dict_size` bytes, the most
    // zstd writes. `sample_sizes` holds `sample_count` sizes, checked above
    // to add up to exactly `samples_buffer.len()`, so every sample zstd
    // reads lies inside `samples_buffer`. zstd reads `params` and writes the
    // tuned `k` and `d` back to it; it keeps none of the pointers after it
    // returns.
    let dict_size = unsafe {
        zstd_sys::ZDICT_optimizeTrainFromBuffer_cover(
            dict_buffer.as_mut_ptr().cast::<c_void>(),
            max_dict_size,
            samples_buffer.as_ptr().cast::<c_void>(),
            sample_sizes.as_ptr(),
            sample_count,
            &raw mut params,
        )
    };

    //Verify if any errors occured in the unsafe function.
    // SAFETY: `ZDICT_isError` only compares its argument with zstd's
    // error-code range and touches no memory.
    if unsafe { zstd_sys::ZDICT_isError(dict_size) } != 0 {
        // SAFETY: `ZDICT_getErrorName` only maps an error code to a pointer
        // to one of zstd's static strings; it reads and writes no memory of
        // ours.
        let name = unsafe { zstd_sys::ZDICT_getErrorName(dict_size) };
        // SAFETY: `dict_size` is a zstd error code, checked just above, and
        // for every error code `ZDICT_getErrorName` returns a pointer to a
        // static, NUL-terminated string, which outlives the borrow here.
        let e = unsafe { std::ffi::CStr::from_ptr(name) }.to_string_lossy();
        return Err(ProcessingError::DictionaryError(e.to_string()));
    }

    /*Set final length of buffer so that Rust knows how much data is within
    it as the unsafe C function from zstd has written to it.*/
    // SAFETY: on success zstd returns the dictionary's size, at most
    // `max_dict_size` (the buffer's capacity), and has initialised that
    // many bytes at the start of `dict_buffer`.
    unsafe { dict_buffer.set_len(dict_size) };

    /*Return the dictionary buffer.*/
    Ok(dict_buffer)
}

/// Selects the chunks a dictionary is trained on and joins them into one
/// buffer, as zstd's trainers take them.
///
/// When every unique chunk fits in `max_samples_size`, all of them are
/// used. Otherwise the chunks are taken at a step through `sorted_hashes`,
/// so the samples come from the whole set, not only its start. Chunk sizes
/// aren't known before a chunk is read, so the step starts from the
/// average size and is corrected after each batch from the sizes read so
/// far, aiming to spend the rest of the limit on the hashes left. A chunk
/// that would take the samples over the limit is skipped, and sampling
/// ends once the limit is reached exactly. If `total_data_size` was too
/// small and the chunks don't all fit after all, the step is corrected the
/// same way from then on.
///
/// # Arguments
///
/// * `sorted_hashes`: Every unique chunk hash, in the order to write the
///   chunks in.
/// * `total_data_size`: The total combined size in bytes of all unique chunks.
/// * `max_samples_size`: The most sample bytes to select, from
///   [`DictionaryTraining::sample_limit`]. A limit of 0 selects nothing.
/// * `get_chunk_data`: A callback function for retrieving chunks' data by
///   their hashes, called with up to 256 hashes at a time.
///
/// # Returns
///
/// The selected samples as one continuous buffer, in `sorted_hashes` order,
/// and the size of each sample in that buffer.
///
/// # Errors
///
/// - `ProcessingError::Cancelled` if the callback reports a cancellation,
///   and `ProcessingError::External` with its message for any other error
///   from it.
/// - `ProcessingError::SampleGeneration` if the callback returns anything
///   other than exactly one chunk for each hash it's given.
pub(crate) fn build_train_samples<E, F, H>(
    sorted_hashes: &[H],
    total_data_size: u64,
    max_samples_size: u64,
    get_chunk_data: &F,
) -> Result<(Vec<u8>, Vec<usize>), ProcessingError>
where
    E: std::error::Error + IsCancelled,
    F: Fn(&[H]) -> Result<Vec<Vec<u8>>, E> + ?Sized,
    H: Copy,
{
    /*Reserve the most the samples can add up to, so the buffer doesn't
    grow by doubling, which copies it and can leave up to half its
    capacity unused while zstd trains. A size that doesn't fit in memory
    isn't reserved; the samples couldn't fit either.*/
    if max_samples_size == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut samples_buffer: Vec<u8> = Vec::with_capacity(
        usize::try_from(total_data_size.min(max_samples_size)).unwrap_or(0),
    );
    let mut samples_size: u64 = 0;

    /*Data that fits under the limit gets a step of 1 and uses every chunk;
    the step is then left alone unless a chunk doesn't fit.*/
    let mut sampling = total_data_size > max_samples_size;
    let mut step = usize::try_from(total_data_size.div_ceil(max_samples_size))
        .unwrap_or(usize::MAX)
        .max(1);
    let mut sample_sizes: Vec<usize> =
        Vec::with_capacity(sorted_hashes.len().div_ceil(step));

    /*The chunks are fetched SAMPLE_BATCH at a time, so a host that reads
    them from storage can read neighbouring chunks together.*/
    let mut next = 0;
    let mut batch: Vec<H> = Vec::with_capacity(SAMPLE_BATCH);
    while next < sorted_hashes.len() {
        batch.clear();
        while batch.len() < SAMPLE_BATCH {
            let Some(&hash) = sorted_hashes.get(next) else {
                break;
            };
            batch.push(hash);
            next = next.saturating_add(step);
        }

        for sample in fetch_samples(get_chunk_data, &batch)? {
            /*Written as a subtraction, which can't overflow: the samples
            never pass the limit.*/
            let size = sample.len() as u64;
            if size > max_samples_size - samples_size {
                sampling = true;
                continue;
            }
            samples_size += size;
            sample_sizes.push(sample.len());
            samples_buffer.extend_from_slice(&sample);
            if samples_size == max_samples_size {
                return Ok((samples_buffer, sample_sizes));
            }
        }

        /*Aim the rest of the limit at the hashes left: as many chunks as
        fit at the average size so far, spread over them.*/
        if sampling && next < sorted_hashes.len() {
            let taken = (sample_sizes.len() as u64).max(1);
            let average = (samples_size / taken).max(1);
            let fit = ((max_samples_size - samples_size) / average).max(1);
            let hashes_left = (sorted_hashes.len() - next) as u64;
            step = usize::try_from(hashes_left.div_ceil(fit))
                .unwrap_or(usize::MAX)
                .max(1);
        }
    }

    Ok((samples_buffer, sample_sizes))
}

/// How many chunks [`build_train_samples`] asks the chunk callback for at
/// once.
const SAMPLE_BATCH: usize = 256;

/// Reads the chunks stored under `hashes` with `get_chunk_data`, mapping
/// the callback's errors to `ProcessingError`.
fn fetch_samples<E, F, H>(
    get_chunk_data: &F,
    hashes: &[H],
) -> Result<Vec<Vec<u8>>, ProcessingError>
where
    E: std::error::Error + IsCancelled,
    F: Fn(&[H]) -> Result<Vec<Vec<u8>>, E> + ?Sized,
    H: Copy,
{
    let chunks = get_chunk_data(hashes).map_err(|e| {
        if e.is_cancelled() {
            ProcessingError::Cancelled
        } else {
            ProcessingError::External(e.to_string())
        }
    })?;

    /*A hash names exactly one chunk, so any other count means the callback
    broke its contract.*/
    if chunks.len() == hashes.len() {
        Ok(chunks)
    } else {
        Err(ProcessingError::SampleGeneration(format!(
            "the chunk callback returned {} chunks for {} hashes",
            chunks.len(),
            hashes.len()
        )))
    }
}

/// Training samples joined into one buffer, and the size of each.
type TrainingSamples = (Vec<u8>, Vec<usize>);

/// The compressed size of a set of unique chunks, estimated by
/// [`SizeEstimator::estimate`], in bytes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SizeEstimate {
    /// The trained dictionary, or 0 if none could be trained.
    pub dictionary: u64,
    /// Every chunk, compressed.
    pub chunks: u64,
    /// The encoded chunk index: each chunk's hash, offset and compressed
    /// length.
    pub chunk_index: u64,
}

impl SizeEstimate {
    /// The three sizes added up.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.dictionary + self.chunks + self.chunk_index
    }
}

/// Estimates how small one set of unique chunks compresses, for comparing
/// window and dictionary sizes before compressing (auto-tune's trials).
///
/// Holds the chunks' hashes, in the order to write them, and keeps the
/// training sample of its last estimate, with the sample limit it was
/// taken at. Estimates whose dictionary sizes give the same limit reuse
/// it: every size up to 128 KiB takes the same 16 MiB. Only one is kept.
/// The sample is always of the chunks the estimator holds, as they can't
/// be changed; [`SizeEstimator::into_hashes`] frees it and gives the hashes
/// back for compressing.
pub struct SizeEstimator<H> {
    sorted_hashes: Vec<H>,
    total_data_size: u64,
    samples: Mutex<Option<(u64, Arc<TrainingSamples>)>>,
}

impl<H> std::fmt::Debug for SizeEstimator<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SizeEstimator")
            .field("chunks", &self.sorted_hashes.len())
            .field("total_data_size", &self.total_data_size)
            .finish_non_exhaustive()
    }
}

impl<H> SizeEstimator<H> {
    /// An estimator for the chunks `sorted_hashes` lists, in the order to
    /// write them, with no sample taken yet.
    ///
    /// # Arguments
    ///
    /// * `sorted_hashes`: Every unique chunk hash, once each, in the order
    ///   to write the chunks in.
    /// * `total_data_size`: The chunks' total size in bytes.
    #[must_use]
    pub fn new(sorted_hashes: Vec<H>, total_data_size: u64) -> Self {
        Self { sorted_hashes, total_data_size, samples: Mutex::new(None) }
    }

    /// The chunks' hashes, in the order to write them.
    #[must_use]
    pub fn hashes(&self) -> &[H] {
        &self.sorted_hashes
    }

    /// The chunks' total size in bytes.
    #[must_use]
    pub fn total_data_size(&self) -> u64 {
        self.total_data_size
    }

    /// The chunks' hashes, in the order to write them, freeing the kept
    /// sample.
    #[must_use]
    pub fn into_hashes(self) -> Vec<H> {
        self.sorted_hashes
    }
}

impl<H> SizeEstimator<H>
where
    H: Hashable,
{
    /// Estimates the compressed size of the chunks, in their order, with a
    /// dictionary of up to `dictionary_size` bytes.
    ///
    /// The dictionary is trained with zstd's default trainer on the sample
    /// [`DictionaryTraining::Fast`] takes, whatever level the archive will
    /// be built with: the estimates only rank sizes. Every chunk is then
    /// compressed at `compression_level`, capped at 7, on `worker_count`
    /// threads (`0` uses the available parallelism), keeping only the
    /// sizes; level 7 ranks sizes much as higher levels do, for less time.
    /// If no dictionary can be trained, as with too little distinct data,
    /// the chunks are compressed without one, as `ArchiveBuilder::build`
    /// does. Below [`MIN_DICTIONARY_SIZE`], no samples are read.
    ///
    /// `get_chunk_data` returns the chunks for a list of hashes, in that
    /// order. It's called from several threads at once.
    ///
    /// # Errors
    ///
    /// - `SpriteShrinkError::Processing` if `dictionary_size` is more than
    ///   [`MAX_DICTIONARY_SIZE`], the dictionary samples can't be taken, or
    ///   `get_chunk_data` fails while they're read. Only its message is kept.
    /// - `SpriteShrinkError::Archive` if compressing fails, or
    ///   `get_chunk_data` fails while chunks are read to compress. Only its
    ///   message is kept.
    /// - `SpriteShrinkError::Cancelled` if `get_chunk_data` reports a
    ///   cancellation.
    pub fn estimate<E, F>(
        &self,
        dictionary_size: u64,
        compression_level: i32,
        worker_count: usize,
        get_chunk_data: F,
    ) -> Result<SizeEstimate, SpriteShrinkError>
    where
        E: std::error::Error + IsCancelled + Send + Sync + 'static,
        F: Fn(&[H]) -> Result<Vec<Vec<u8>>, E> + Send + Sync + 'static,
    {
        let capacity = dictionary_capacity(dictionary_size)?;
        let samples = self.trial_samples(dictionary_size, &get_chunk_data)?;
        test_compression(
            &self.sorted_hashes,
            worker_count,
            capacity,
            &samples.0,
            &samples.1,
            compression_level,
            get_chunk_data,
        )
    }

    /// The samples for a dictionary of `dictionary_size` bytes: the kept
    /// ones if they were taken at the same limit, otherwise new ones read
    /// through `get_chunk_data`, which are kept instead.
    fn trial_samples<E, F>(
        &self,
        dictionary_size: u64,
        get_chunk_data: &F,
    ) -> Result<Arc<TrainingSamples>, ProcessingError>
    where
        E: std::error::Error + IsCancelled,
        F: Fn(&[H]) -> Result<Vec<Vec<u8>>, E>,
    {
        let limit = DictionaryTraining::Fast.sample_limit(dictionary_size);
        /*A panic while the lock was held left either the old samples or
        none, both usable.*/
        let mut kept =
            self.samples.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((kept_limit, samples)) = kept.as_ref()
            && *kept_limit == limit
        {
            return Ok(Arc::clone(samples));
        }
        /*Dropped before the next are read, so two are never held.*/
        *kept = None;
        let samples = Arc::new(build_train_samples(
            &self.sorted_hashes,
            self.total_data_size,
            limit,
            get_chunk_data,
        )?);
        *kept = Some((limit, Arc::clone(&samples)));
        Ok(samples)
    }
}

/// Trains a dictionary of up to `dictionary_size` bytes on `samples`
/// (`sample_sizes` gives each one's size) with zstd's default trainer, then
/// compresses every chunk with it at `compression_level`, capped at 7, on
/// `worker_count` threads, keeping only the sizes. Without a dictionary,
/// as when training fails on too little distinct data, the chunks are
/// compressed without one, which is what `ArchiveBuilder::build` does with
/// the same input.
///
/// # Errors
///
/// `SpriteShrinkError` if reading the chunks or compressing them fails.
fn test_compression<E, F, H>(
    sorted_hashes: &[H],
    worker_count: usize,
    dictionary_size: usize,
    samples: &[u8],
    sample_sizes: &[usize],
    compression_level: i32,
    get_chunk_data: F,
) -> Result<SizeEstimate, SpriteShrinkError>
where
    E: std::error::Error + IsCancelled + Send + Sync + 'static,
    F: Fn(&[H]) -> Result<Vec<Vec<u8>>, E> + Send + Sync + 'static,
    H: Hashable,
{
    //No samples: the size is under MIN_DICTIONARY_SIZE, or there's no data.
    let dictionary = if samples.is_empty() {
        Vec::new()
    } else {
        zstd::dict::from_continuous(
            samples,
            sample_sizes,
            dictionary_size, //Max dictionary size in bytes
        )
        .unwrap_or_default()
    };

    //Add up the compressed sizes instead of storing the data.
    let mut compressed_size = 0_u64;
    let add_chunk_size = |chunk: &[u8]| -> Result<(), E> {
        compressed_size += chunk.len() as u64;
        Ok(())
    };

    let chunk_index = compress_chunks(
        worker_count,
        &dictionary,
        sorted_hashes,
        compression_level.min(7),
        &get_chunk_data,
        add_chunk_size,
    )?;

    Ok(SizeEstimate {
        dictionary: dictionary.len() as u64,
        chunks: compressed_size,
        chunk_index: encode(&chunk_index).len() as u64,
    })
}

impl<H: Copy> CheckedManifest<H> {
    /// Calculates which chunks, and which bytes of each, a read of
    /// `seek_length` bytes from `seek_offset` in the original file needs.
    ///
    /// # Returns
    ///
    /// One `SeekMetadata` per chunk, in file order: the chunk's `hash`, and
    /// the `start` and `end` of the range to copy from it once it's
    /// decompressed. A `seek_length` of 0 returns an empty `Vec`.
    ///
    /// The manifest was checked when this was made, so the chunks lie end to
    /// end and the first one needed is found by binary search: planning a
    /// read costs about the number of chunks it touches, not the file's
    /// size.
    ///
    /// # Errors
    ///
    /// `SpriteShrinkError::Processing` if the requested range ends past the end
    /// of the file, including when `seek_offset + seek_length` overflows a
    /// `u64`.
    pub fn seek_chunks(
        &self,
        seek_offset: u64,
        seek_length: u64,
    ) -> Result<Vec<SeekMetadata<H>>, SpriteShrinkError> {
        /*The chunks lie end to end, or picking them by offset below would
        return the wrong bytes. So no offset + length can overflow: each is
        at most the file size.*/
        let original_file_size = self.size();
        let chunk_metadata = &self.manifest().chunk_metadata;

        /*Using the calculated file size, if the seek request is beyond the file
        size fail early. A request whose end doesn't fit in a u64 is beyond it
        too.*/
        let seek_end = seek_offset
            .checked_add(seek_length)
            .filter(|&end| end <= original_file_size)
            .ok_or_else(|| {
                ProcessingError::SeekOutOfBounds(format!(
                    "{seek_length} bytes at offset {seek_offset} in a \
                 {original_file_size}-byte file"
                ))
            })?;

        /*A zero-length read needs no chunks. Without this, a request inside a
        chunk would return that chunk with an empty range.*/
        if seek_length == 0 {
            return Ok(Vec::new());
        }

        //Prepare the return vector
        let mut required_chunks: Vec<SeekMetadata<H>> = Vec::new();

        /*The chunks lie end to end, so their ends never decrease, and the
        chunks that end at or before seek_offset are a prefix of the list.
        Binary search finds where that prefix stops, so a read near the end of
        a large file doesn't walk every chunk before it.*/
        let first = chunk_metadata.partition_point(|chunk| {
            chunk.offset + u64::from(chunk.length) <= seek_offset
        });

        for chunk_meta in chunk_metadata.iter().skip(first) {
            //Calculate start offset of the chunk within the virtual file.
            let chunk_start_offset = chunk_meta.offset;
            //Calculate end offset of the chunk within the virtual file.
            let chunk_end_offset =
                chunk_meta.offset + u64::from(chunk_meta.length);

            //Check if a chunk is found within the desired range.
            if (chunk_start_offset < seek_end)
                && (chunk_end_offset > seek_offset)
            {
                /*Calculate and record the start offset within the chunk of the
                desired data.
                If the seek offset is before the chunk offset it will be 0.*/
                let read_start_in_chunk =
                    seek_offset.saturating_sub(chunk_start_offset);

                /*Calculate and record the end offset within the chunk of the
                desired data.
                If the seek offset is after the end of the chunk, it will be the
                data length of the chunk.*/
                let read_end_in_chunk = (seek_end - chunk_start_offset)
                    .min(chunk_meta.length.into());

                /*Add the gathered data to the return vector. */
                required_chunks.push(SeekMetadata::new(
                    chunk_meta.hash,
                    read_start_in_chunk,
                    read_end_in_chunk,
                ));
            }
            /*If a chunk is found beyond the end of the seek request, end the
            loop.*/
            else if chunk_start_offset >= seek_end {
                break;
            }
        }

        Ok(required_chunks)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        io,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use fastcdc::v2020::{FastCDC, Normalization};
    use proptest::{prelude::*, sample::Index};
    use sprite_shrink_test_support::tiled_bytes;

    use super::*;
    use crate::lib_structs::{FileManifestParent, SSAChunkMeta};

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

    // Files are streamed through StreamCDC with these limits (`compress.rs`
    // and the CLI's `optical.rs`). If they drift apart, the same file is
    // cut differently depending on which path compressed it.
    #[test]
    fn window_size_limits_are_fastcdc_s() {
        assert_eq!(MIN_WINDOW_SIZE, u64::from(AVERAGE_MIN));
        assert_eq!(MAX_WINDOW_SIZE, u64::from(AVERAGE_MAX));
    }

    #[test]
    fn max_chunk_len_is_the_largest_window_s_largest_chunk() {
        let (_, _, max_size) = chunker_sizes(MAX_WINDOW_SIZE).unwrap();
        assert_eq!(usize::try_from(max_size).unwrap(), MAX_CHUNK_LEN);
    }

    #[test]
    fn window_size_must_be_within_fastcdc_limits() {
        for window_size in [MIN_WINDOW_SIZE, 2048, MAX_WINDOW_SIZE] {
            let sizes = chunker_sizes(window_size);
            assert!(sizes.is_ok(), "window size {window_size}: {sizes:?}");
        }

        // 2^34 + 2048 used to be truncated to a 2048-byte window.
        let rejected = [
            0,
            MIN_WINDOW_SIZE - 1,
            MAX_WINDOW_SIZE + 1,
            u64::from(u32::MAX) + 1,
            (1 << 34) + 2048,
            u64::MAX,
        ];
        for window_size in rejected {
            let sizes = chunker_sizes(window_size);
            assert!(
                matches!(
                    sizes,
                    Err(ProcessingError::InvalidWindowSize(size)) if size == window_size
                ),
                "window size {window_size}: {sizes:?}"
            );
        }
    }

    #[test]
    fn invalid_window_size_message_names_the_value_and_range() {
        assert_eq!(
            ProcessingError::InvalidWindowSize(100).to_string(),
            "Window size 100 is outside the supported range of 256 to \
             4194304 bytes"
        );
    }

    // Archives store these hashes, and new data only deduplicates against
    // an existing archive if it hashes and chunks the same way. A failure
    // here after a dependency upgrade means xxhash or FastCDC changed their
    // output.
    #[test]
    fn chunk_hashes_are_pinned() {
        assert_eq!(u64::from_bytes_with_seed(b""), 0xa63f_e93c_61f7_8d72);
        assert_eq!(u64::from_bytes_with_seed(b"abc"), 0x8e4f_aaf4_2353_5806);
        assert_eq!(
            u128::from_bytes_with_seed(b""),
            0xd8d4_5ad7_f57e_c110_9b90_b1dd_4d15_9b1c
        );
        assert_eq!(
            u128::from_bytes_with_seed(b"abc"),
            0xef42_d376_4298_be2f_8e4f_aaf4_2353_5806
        );
    }

    type ChunkResult = Result<Vec<Vec<u8>>, SpriteShrinkError>;

    /// A chunk callback that reads each requested chunk from `chunks`.
    fn read_from(
        chunks: HashMap<u64, Vec<u8>>,
    ) -> impl Fn(&[u64]) -> ChunkResult + Send + Sync + 'static {
        move |hashes| {
            Ok(hashes.iter().map(|hash| chunks[hash].clone()).collect())
        }
    }

    /// A manifest of contiguous chunks with the given lengths, each hashed
    /// as its index.
    /// Checks `manifest` and plans a seek in it, as a host does.
    fn get_seek_chunks(
        manifest: &FileManifestParent<u64>,
        seek_offset: u64,
        seek_length: u64,
    ) -> Result<Vec<SeekMetadata<u64>>, SpriteShrinkError> {
        CheckedManifest::new(manifest.clone())?
            .seek_chunks(seek_offset, seek_length)
    }

    fn manifest_of(lengths: &[u32]) -> FileManifestParent<u64> {
        let mut offset = 0;
        let chunk_metadata: Vec<SSAChunkMeta<u64>> = lengths
            .iter()
            .zip(0..)
            .map(|(&length, hash)| {
                let meta = SSAChunkMeta { hash, offset, length };
                offset += u64::from(length);
                meta
            })
            .collect();

        FileManifestParent {
            chunk_count: chunk_metadata.len() as u64,
            chunk_metadata,
        }
    }

    /*The manifest is checked before any chunk is picked. The second case
    used to overflow adding the offset to the length, a panic in debug
    builds.*/
    #[test]
    fn a_seek_in_a_manifest_whose_chunks_do_not_lie_end_to_end_fails() {
        use crate::parsing::ParsingError;

        let mut gap = manifest_of(&[50, 50]);
        gap.chunk_metadata[1].offset = 60;
        let mut overflowing = manifest_of(&[50, 50]);
        overflowing.chunk_metadata[1].offset = u64::MAX - 10;

        for manifest in [gap, overflowing] {
            let result = get_seek_chunks(&manifest, 0, 100);
            assert!(
                matches!(
                    result,
                    Err(SpriteShrinkError::Parsing(
                        ParsingError::InvalidManifest(_)
                    ))
                ),
                "{result:?}"
            );
        }
    }

    fn is_out_of_bounds<T>(result: &Result<T, SpriteShrinkError>) -> bool {
        matches!(
            result,
            Err(SpriteShrinkError::Processing(
                ProcessingError::SeekOutOfBounds(_)
            ))
        )
    }

    #[test]
    fn seek_may_end_at_the_end_of_the_file_but_not_past_it() {
        let manifest = manifest_of(&[10, 20, 30]);

        assert_eq!(get_seek_chunks(&manifest, 0, 60).unwrap().len(), 3);
        assert_eq!(
            get_seek_chunks(&manifest, 50, 10).unwrap(),
            [SeekMetadata::new(2, 20, 30)]
        );
        assert!(is_out_of_bounds(&get_seek_chunks(&manifest, 0, 61)));
        assert!(is_out_of_bounds(&get_seek_chunks(&manifest, 60, 1)));
        assert!(is_out_of_bounds(&get_seek_chunks(&manifest, 61, 0)));
    }

    #[test]
    fn seek_whose_end_overflows_is_out_of_bounds() {
        let manifest = manifest_of(&[10, 20, 30]);

        let overflowing = [(u64::MAX, 1), (1, u64::MAX), (5, u64::MAX - 2)];
        for (offset, length) in overflowing {
            assert!(
                is_out_of_bounds(&get_seek_chunks(&manifest, offset, length)),
                "{length} bytes at {offset}"
            );
        }
    }

    #[test]
    fn zero_length_seek_needs_no_chunks() {
        let manifest = manifest_of(&[10, 20, 30]);

        // Inside a chunk, on a boundary, and at the end of the file.
        for offset in [0, 5, 10, 59, 60] {
            assert_eq!(
                get_seek_chunks(&manifest, offset, 0).unwrap(),
                [],
                "offset {offset}"
            );
        }
        assert_eq!(get_seek_chunks(&manifest_of(&[]), 0, 0).unwrap(), []);
    }

    proptest! {
        /// Joining the ranges `get_seek_chunks` returns reads exactly the
        /// requested bytes, and every range it returns is needed.
        #[test]
        fn seek_chunks_cover_exactly_the_requested_range(
            lengths in proptest::collection::vec(1..=64_u32, 0..16),
            start in any::<Index>(),
            len in any::<Index>(),
        ) {
            let manifest = manifest_of(&lengths);
            let data = test_bytes(lengths.iter().map(|&l| l as usize).sum());
            let offset = start.index(data.len() + 1);
            let length = len.index(data.len() - offset + 1);

            let seeks = get_seek_chunks(
                &manifest,
                offset as u64,
                length as u64,
            )
            .unwrap();

            let at = |n: u64| usize::try_from(n).unwrap();
            let mut read = Vec::new();
            for seek in &seeks {
                prop_assert!(seek.start_offset < seek.end_offset, "{seek:?}");
                let chunk_start =
                    at(manifest.chunk_metadata[at(seek.hash)].offset);
                read.extend_from_slice(
                    &data[chunk_start + at(seek.start_offset)
                        ..chunk_start + at(seek.end_offset)],
                );
            }
            prop_assert_eq!(read, &data[offset..offset + length]);
        }
    }

    /// Ten chunks of distinct sizes, keyed by hash 0 to 9. Chunk `i` is
    /// `100 + i` bytes of the value `i`.
    fn numbered_chunks() -> HashMap<u64, Vec<u8>> {
        (0_u8..10)
            .map(|i| (u64::from(i), vec![i; 100 + usize::from(i)]))
            .collect()
    }

    /// Samples `chunks` in hash order with `build_train_samples`.
    fn samples_of(
        chunks: HashMap<u64, Vec<u8>>,
        max_samples_size: u64,
    ) -> (Vec<u8>, Vec<usize>) {
        let mut hashes: Vec<u64> = chunks.keys().copied().collect();
        hashes.sort_unstable();
        let total = chunks.values().map(|c| c.len() as u64).sum();
        build_train_samples(
            &hashes,
            total,
            max_samples_size,
            &read_from(chunks),
        )
        .unwrap()
    }

    /// The chunks `numbered_chunks` stores under `hashes`, joined.
    fn joined_chunks(hashes: &[u8]) -> Vec<u8> {
        hashes.iter().flat_map(|&i| vec![i; 100 + usize::from(i)]).collect()
    }

    #[test]
    fn samples_are_every_chunk_in_order_when_they_fit() {
        let chunks = numbered_chunks();
        let mut hashes: Vec<u64> = chunks.keys().copied().collect();
        hashes.sort_unstable();
        let total = chunks.values().map(|c| c.len() as u64).sum();

        let (buffer, sizes) = build_train_samples(
            &hashes,
            total,
            MAX_SAMPLES_SIZE,
            &read_from(chunks),
        )
        .unwrap();

        let all: Vec<u8> = (0..10).collect();
        assert_eq!(sizes, (100..110).collect::<Vec<usize>>());
        assert_eq!(buffer, joined_chunks(&all));
    }

    #[test]
    fn samples_step_through_the_hashes_when_over_the_limit() {
        // 1045 bytes against a 400-byte limit gives a step of 3. Hashes 0,
        // 3 and 6 add up to 309 bytes; 9 would take them to 418.
        let (buffer, sizes) = samples_of(numbered_chunks(), 400);

        assert_eq!(sizes, [100, 103, 106]);
        assert_eq!(buffer, joined_chunks(&[0, 3, 6]));
    }

    #[test]
    fn samples_end_exactly_at_the_limit() {
        // A step of 3 again: 0, 3, 6 and 9 add up to exactly 418 bytes.
        let (_, sizes) = samples_of(numbered_chunks(), 418);
        assert_eq!(sizes, [100, 103, 106, 109]);
    }

    /// Regression: with the step fixed from the average chunk size,
    /// chunks larger than average at the stepped positions filled the
    /// limit halfway through the hashes, and the rest gave no samples.
    #[test]
    fn samples_reach_the_end_of_the_hashes_within_the_limit() {
        // Every fourth chunk is 300 bytes, the rest 100: 614,400 bytes in
        // all. A quarter of that gives a step of 4, which lands on the
        // 300-byte chunks only, twice the average.
        let chunks: HashMap<u64, Vec<u8>> = (0_u16..4096)
            .map(|i| {
                let size = if i % 4 == 0 { 300 } else { 100 };
                let bytes = i.to_le_bytes();
                (
                    u64::from(i),
                    bytes.iter().copied().cycle().take(size).collect(),
                )
            })
            .collect();
        let limit = 614_400 / 4;

        let mut hashes: Vec<u64> = chunks.keys().copied().collect();
        hashes.sort_unstable();
        let fetched = AtomicUsize::new(0);
        let read = |requested: &[u64]| -> ChunkResult {
            fetched.fetch_add(requested.len(), Ordering::Relaxed);
            Ok(requested.iter().map(|hash| chunks[hash].clone()).collect())
        };

        let (buffer, sizes) =
            build_train_samples(&hashes, 614_400, limit, &read).unwrap();

        let taken: usize = sizes.iter().sum();
        assert!(taken as u64 <= limit, "{taken} bytes");
        let last = &buffer[taken - sizes[sizes.len() - 1]..];
        let last_hash = u16::from_le_bytes([last[0], last[1]]);
        assert!(last_hash >= 4096 - 256, "last sample is chunk {last_hash}");

        // A total far too small, as a caller of `ArchiveBuilder::new` could
        // pass, takes chunks in order until the limit, then stops reading
        // rather than fetching every chunk left.
        fetched.store(0, Ordering::Relaxed);
        let (_, sizes) = build_train_samples(&hashes, 0, limit, &read).unwrap();
        assert!(sizes.iter().sum::<usize>() as u64 <= limit);
        let fetched = fetched.load(Ordering::Relaxed);
        assert!(fetched < 2048, "{fetched} chunks fetched");
    }

    #[test]
    fn sample_limits_follow_the_dictionary_size_within_bounds() {
        const MIB: u64 = 1024 * 1024;
        for training in [DictionaryTraining::Fast, DictionaryTraining::Optimize]
        {
            assert_eq!(training.sample_limit(16 * 1024), 16 * MIB);
            assert_eq!(training.sample_limit(MIB), 128 * MIB);
            assert_eq!(
                training.sample_limit(MAX_DICTIONARY_SIZE),
                MAX_SAMPLES_SIZE
            );
        }
        assert_eq!(
            DictionaryTraining::Full.sample_limit(16 * 1024),
            MAX_SAMPLES_SIZE
        );
        // zstd can't train a dictionary this small, so nothing is sampled.
        for training in [
            DictionaryTraining::Fast,
            DictionaryTraining::Optimize,
            DictionaryTraining::Full,
        ] {
            assert_eq!(training.sample_limit(MIN_DICTIONARY_SIZE - 1), 0);
            assert_ne!(training.sample_limit(MIN_DICTIONARY_SIZE), 0);
        }
    }

    #[test]
    fn samples_of_no_chunks_are_empty() {
        let (buffer, sizes) = samples_of(HashMap::new(), 400);
        assert!(buffer.is_empty() && sizes.is_empty());
    }

    #[test]
    fn samples_need_exactly_one_chunk_per_hash() {
        // Two hashes are asked for together. A hash names one chunk, so any
        // other count means the callback broke its contract.
        for count in [0, 3] {
            let result = build_train_samples(
                &[1_u64, 2],
                200,
                MAX_SAMPLES_SIZE,
                &|_: &[u64]| -> ChunkResult { Ok(vec![vec![7; 100]; count]) },
            );
            let Err(ProcessingError::SampleGeneration(message)) = result else {
                panic!("{count} chunks per hash: {result:?}");
            };
            assert_eq!(
                message,
                format!(
                    "the chunk callback returned {count} chunks for 2 hashes"
                )
            );
        }
    }

    #[test]
    fn samples_report_cancellation_and_other_callback_errors() {
        let cancelled = build_train_samples(
            &[1_u64],
            100,
            MAX_SAMPLES_SIZE,
            &|_: &[u64]| -> ChunkResult { Err(SpriteShrinkError::Cancelled) },
        );
        assert!(
            matches!(cancelled, Err(ProcessingError::Cancelled)),
            "{cancelled:?}"
        );

        let failed = build_train_samples(
            &[1_u64],
            100,
            MAX_SAMPLES_SIZE,
            &|_: &[u64]| -> ChunkResult {
                Err(io::Error::other("disk read failed").into())
            },
        );
        let Err(ProcessingError::External(message)) = failed else {
            panic!("{failed:?}");
        };
        assert!(message.contains("disk read failed"), "{message}");
    }

    /// The unique chunks of a 256 KiB ROM-like file cut with a 1 KiB window:
    /// enough distinct data to train a dictionary on.
    fn rom_chunks() -> HashMap<u64, Vec<u8>> {
        let data = tiled_bytes(0x5EED_0007, 256 * 1024);
        let (min_size, avg_size, max_size) = chunker_sizes(1024).unwrap();
        FastCDC::with_level_and_seed(
            &data,
            min_size,
            avg_size,
            max_size,
            Normalization::Level0,
            SS_SEED,
        )
        .map(|chunk| {
            let bytes =
                data[chunk.offset..chunk.offset + chunk.length].to_vec();
            (u64::from_bytes_with_seed(&bytes), bytes)
        })
        .collect()
    }

    /// `rom_chunks` as `(sorted hashes, total size, chunks)`.
    fn rom_store() -> (Vec<u64>, u64, HashMap<u64, Vec<u8>>) {
        let chunks = rom_chunks();
        let mut hashes: Vec<u64> = chunks.keys().copied().collect();
        hashes.sort_unstable();
        let total = chunks.values().map(|c| c.len() as u64).sum();
        (hashes, total, chunks)
    }

    #[test]
    fn opt_dictionary_trains_on_enough_samples() {
        let (hashes, total, chunks) = rom_store();
        let (buffer, sizes) = build_train_samples(
            &hashes,
            total,
            MAX_SAMPLES_SIZE,
            &read_from(chunks),
        )
        .unwrap();

        let dictionary =
            gen_zstd_opt_dict(&buffer, &sizes, 4096, 1, 19).unwrap();
        assert!(
            !dictionary.is_empty() && dictionary.len() <= 4096,
            "{} bytes",
            dictionary.len()
        );
    }

    #[test]
    fn opt_dictionary_reports_too_little_sample_data() {
        // zstd's trainers reject fewer than 5 training samples.
        let buffer = tiled_bytes(1, 400);
        for sizes in [vec![], vec![100; 4]] {
            let used: usize = sizes.iter().sum();
            let result =
                gen_zstd_opt_dict(&buffer[..used], &sizes, 4096, 1, 19);
            assert!(
                matches!(result, Err(ProcessingError::DictionaryError(_))),
                "{} samples: {result:?}",
                sizes.len()
            );
        }
    }

    #[test]
    fn opt_dictionary_rejects_sizes_that_do_not_match_the_buffer() {
        // Sizes adding up to more than the buffer would have zstd read past
        // its end. Fewer bytes than the buffer holds is rejected the same
        // way, as `zstd::dict::from_continuous` does.
        let buffer = tiled_bytes(1, 1000);
        for sizes in [vec![100; 11], vec![100; 9], vec![usize::MAX, 2]] {
            let result = gen_zstd_opt_dict(&buffer, &sizes, 4096, 1, 19);
            let Err(ProcessingError::DictionaryError(message)) = result else {
                panic!("sizes {sizes:?}: {result:?}");
            };
            assert_eq!(
                message,
                "the sample sizes don't add up to the 1000-byte sample buffer"
            );
        }
    }

    /// The estimate for `rom_store` with a 4 KiB dictionary, trained on
    /// every chunk (the store is under the 16 MiB sample).
    fn estimate_rom_store(compression_level: i32) -> (u64, u64) {
        let (hashes, total, chunks) = rom_store();
        let estimate = SizeEstimator::new(hashes, total)
            .estimate(4096, compression_level, 2, read_from(chunks))
            .unwrap();
        (estimate.total(), total)
    }

    #[test]
    fn test_compression_estimates_less_than_repetitive_input() {
        let (estimate, total) = estimate_rom_store(7);
        assert!(estimate > 0, "estimate is 0");
        assert!(
            estimate < total,
            "estimate {estimate} for {total} bytes of input"
        );
    }

    #[test]
    fn test_compression_estimates_too_little_data_without_a_dictionary() {
        // Two unique chunks are too few for zstd to train a dictionary on.
        let chunks: HashMap<u64, Vec<u8>> = [
            (1, tiled_bytes(0x5EED_3501, 1000)),
            (2, tiled_bytes(0x5EED_3502, 1000)),
        ]
        .into();
        let hashes = [1, 2];

        let estimate = SizeEstimator::new(hashes.to_vec(), 2000)
            .estimate(4096, 7, 1, read_from(chunks.clone()))
            .unwrap();

        // What `build` writes for the same input: each chunk compressed on
        // its own, without a dictionary or the content size.
        let mut compressor = zstd::bulk::Compressor::new(7).unwrap();
        compressor.include_contentsize(false).unwrap();
        let expected: usize = hashes
            .iter()
            .map(|hash| compressor.compress(&chunks[hash]).unwrap().len())
            .sum();
        assert_eq!(estimate.dictionary, 0);
        assert_eq!(estimate.chunks, expected as u64);
    }

    #[test]
    fn test_compression_caps_the_level_at_7() {
        let (at_7, _) = estimate_rom_store(7);
        for level in [8, 19, 22] {
            assert_eq!(estimate_rom_store(level).0, at_7, "level {level}");
        }
        assert_ne!(estimate_rom_store(1).0, at_7);
    }
}
