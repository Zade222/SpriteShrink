//! Compressing files into an SSMC archive through the compressor handle.

use std::{
    collections::HashSet,
    ffi::{CStr, c_char, c_void},
    fmt, slice,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicI32, Ordering},
    },
};

use crate::{
    compress::{
        ChunkOptions, ChunkStorage, ChunkedFiles, CompressOptions, InputFile,
        chunk_files,
    },
    ffi::{
        ffi_status::{FfiError, SsCallbackStatus, SsStatus},
        ssmc_write_ffi::SsmcWriteFn,
    },
    lib_error_handling::{IsCancelled, SpriteShrinkError},
    lib_structs::{HASH_TYPE_XXH3_64, HASH_TYPE_XXH3_128, Progress},
    parsing::check_entry_name,
    processing::{chunker_sizes, dictionary_capacity},
};

/// `SsmcChunkOptions::storage`: keep every unique chunk in memory until
/// it's compressed. The fastest, but needs memory for all of them.
pub const SSMC_STORAGE_MEMORY: u8 = 0;

/// `SsmcChunkOptions::storage`: keep only where each unique chunk was
/// first found, about 30 bytes per chunk, and read it again through the
/// input read callback when it's needed, checking its hash. Every input
/// must stay readable and unchanged until compressing finishes.
pub const SSMC_STORAGE_SOURCE: u8 = 1;

/// Fills `buffer` with the `length` bytes of input `input` (numbered as
/// `ssmc_compressor_new` was given them) starting `offset` bytes in.
///
/// It must fill all `length` bytes and return `SS_CALLBACK_STATUS_OK`, or
/// return another value to fail the operation:
/// `SS_CALLBACK_STATUS_CANCELLED` to cancel it, anything else for an error.
///
/// The library calls it from several threads at once, so it must be
/// thread-safe and read at the offset it's given, not from a shared file
/// position.
//
// `Option` so a null pointer from C is a `None` to check, not undefined
// behaviour; cbindgen writes it as a plain function pointer. It spells the
// signature out, as cbindgen doesn't follow an alias inside `Option`.
pub type SsmcInputReadFn = Option<unsafe extern "C" fn(
    user_data: *mut c_void,
    input: usize,
    offset: u64,
    buffer: *mut u8,
    length: usize,
) -> i32>;

/// [`SsmcInputReadFn`] once checked not to be null.
type InputReadCallback = unsafe extern "C" fn(
    user_data: *mut c_void,
    input: usize,
    offset: u64,
    buffer: *mut u8,
    length: usize,
) -> i32;

/// Takes a progress report. `progress` is valid only for the call.
///
/// It returns `SS_CALLBACK_STATUS_OK` to go on, or another value to stop
/// the operation: `SS_CALLBACK_STATUS_CANCELLED` to cancel it, anything
/// else for an error. The library stops at its next check, between
/// chunks, and makes no more reports for that call.
///
/// Reports come from several threads, but never two at once, so it needn't
/// be thread-safe, only callable from any thread.
//
// See `SsmcInputReadFn` for why this is an `Option`.
pub type SsmcProgressFn = Option<unsafe extern "C" fn(
    user_data: *mut c_void,
    progress: *const SsmcProgress,
) -> i32>;

/// [`SsmcProgressFn`] once checked not to be null.
type ProgressCallback = unsafe extern "C" fn(
    user_data: *mut c_void,
    progress: *const SsmcProgress,
) -> i32;

/// One file to compress.
///
/// * `name`: The name stored in the archive, UTF-8 ending in a nul byte,
///   such as `Game (USA).sfc`. It must be usable as a file name in a folder
///   and differ from every other input's.
/// * `size`: The number of bytes to read from the input.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SsmcInput {
    pub name: *const c_char,
    pub size: u64,
}

/// Settings for `ssmc_compressor_chunk`.
///
/// * `hash_type`: `HASH_TYPE_XXH3_64` or `HASH_TYPE_XXH3_128`, the hash the
///   chunks are found and stored by.
/// * `storage`: `SSMC_STORAGE_MEMORY` or `SSMC_STORAGE_SOURCE`.
/// * `window_size`: The average chunk size in bytes, from
///   `MIN_WINDOW_SIZE` to `MAX_WINDOW_SIZE`.
/// * `worker_count`: The most files chunked at once, 0 for one per core.
//
// `hash_type` and `storage` are integers, not enums: C lets any value be
// stored in an enum, and a Rust enum holding a value it doesn't list is
// undefined behaviour.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SsmcChunkOptions {
    pub hash_type: u8,
    pub storage: u8,
    pub window_size: u64,
    pub worker_count: usize,
}

/// Settings for `ssmc_compressor_compress`.
///
/// * `compression_level`: The Zstandard level, 1 to 22.
/// * `dictionary_size`: The largest dictionary to train, in bytes, at most
///   `MAX_DICTIONARY_SIZE`.
/// * `optimize_dictionary`: Train the dictionary with zstd's slower
///   optimizing trainer.
/// * `worker_count`: Threads compressing chunks, 0 for one per core.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SsmcCompressOptions {
    pub compression_level: i32,
    pub dictionary_size: u64,
    pub optimize_dictionary: bool,
    pub worker_count: usize,
}

/// What the compressor is doing when it reports progress.
///
/// cbindgen:rename-all=QualifiedScreamingSnakeCase
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SsmcStage {
    /// Splitting the inputs into chunks. `done` and `total` are bytes.
    Chunking = 0,
    /// Rebuilding each file from the chunks to check it. `done` and
    /// `total` are bytes.
    Verifying = 1,
    /// Training the dictionary. `done` and `total` are 0.
    TrainingDictionary = 2,
    /// Compressing the chunks. `done` and `total` are chunks.
    Compressing = 3,
    /// Building the archive's metadata. `done` and `total` are 0.
    Finalizing = 4,
}

/// A progress report: the stage, and how far through it the compressor
/// is. `done` only goes up within a stage.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SsmcProgress {
    pub stage: SsmcStage,
    pub done: u64,
    pub total: u64,
}

/// What `ssmc_compressor_compress` gives back.
///
/// * `prefix`, `prefix_len`: Every byte of the archive before the
///   compressed data. The archive is the prefix followed by everything the
///   write callback was given, in order. The bytes belong to the
///   compressor and stay valid until it's freed.
/// * `dictionary_size`: The trained dictionary's size in bytes, 0 when the
///   input had too little distinct data to train one.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SsmcCompressed {
    pub prefix: *const u8,
    pub prefix_len: usize,
    pub dictionary_size: u64,
}

/// The host's input read callback and its user data.
#[derive(Clone, Copy)]
struct HostRead {
    read: InputReadCallback,
    user_data: *mut c_void,
}

// SAFETY: `ssmc_compressor_new`'s contract makes `read` safe to call with
// `user_data` from any thread, at the same time from several, until the
// compressor is freed. `HostRead` only passes the pointer to it.
unsafe impl Send for HostRead {}

// SAFETY: sharing `HostRead` only lets several threads call `read` with
// `user_data` at once. `ssmc_compressor_new`'s contract makes that safe:
// `read` must be callable from any thread, by several at the same time,
// until the compressor is freed.
unsafe impl Sync for HostRead {}

impl HostRead {
    /// Fills `buf` with input `input`'s bytes from `offset`.
    fn read(self, input: usize, offset: u64, buf: &mut [u8]) -> Result<(), FfiError> {
        // SAFETY: `buf` is `buf.len()` writable bytes for the whole call.
        // `ssmc_compressor_new`'s contract makes `read` safe to call with
        // `user_data` from this thread, writing at most `length` bytes.
        let code = unsafe {
            (self.read)(self.user_data, input, offset, buf.as_mut_ptr(), buf.len())
        };
        FfiError::check(code)
    }
}

/// The host's progress callback and its user data.
#[derive(Clone, Copy)]
struct HostProgress {
    callback: ProgressCallback,
    user_data: *mut c_void,
}

// SAFETY: `ssmc_compressor_set_progress`'s contract makes `callback` safe
// to call with `user_data` from any thread, one call at a time, until the
// compressor is freed or the callback replaced. `Reporter` makes every call
// under its lock.
unsafe impl Send for HostProgress {}

// SAFETY: sharing `HostProgress` lets several threads reach `callback`, but
// it's only called through `Reporter`, which holds its lock for each call,
// so calls never overlap. `ssmc_compressor_set_progress`'s contract makes
// `callback` safe to call with `user_data` from any thread, one call at a
// time, until the compressor is freed or the callback replaced.
unsafe impl Sync for HostProgress {}

/// Why a callback stopped the current call: 0 while nothing has, otherwise
/// the code a progress callback returned. Shared with the `cancelled` check
/// the chunked files keep, which outlives any one call.
#[derive(Debug, Default)]
struct Stop(AtomicI32);

impl Stop {
    /// Records `code` if nothing has stopped the call yet.
    fn set(&self, code: i32) {
        let _first = self.0.compare_exchange(0, code, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// The status a callback stopped the call with, if one did.
    fn status(&self) -> Option<SsStatus> {
        match self.0.load(Ordering::Relaxed) {
            0 => None,
            code => Some(FfiError::check(code).map_or_else(SsStatus::from, |()| SsStatus::Ok)),
        }
    }
}

/// Reports one call's progress to the host, one report at a time.
struct Reporter {
    host: Option<HostProgress>,
    /// The latest report. Held while the host's callback runs.
    state: Mutex<SsmcProgress>,
    stop: Arc<Stop>,
}

impl Reporter {
    fn new(host: Option<HostProgress>, stop: Arc<Stop>) -> Self {
        let state = SsmcProgress { stage: SsmcStage::Chunking, done: 0, total: 0 };
        Self { host, state: Mutex::new(state), stop }
    }

    /// Changes the report with `update` and sends it, unless the host has
    /// asked to stop.
    fn send(&self, update: impl FnOnce(&mut SsmcProgress)) {
        let Some(host) = self.host else {
            return;
        };
        // A poisoned lock only means a report panicked, and the panic
        // aborts the process.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        /*Checked under the lock, so no report follows the one that asked
        to stop.*/
        if self.stop.status().is_some() {
            return;
        }
        update(&mut state);
        let report: *const SsmcProgress = &raw const *state;
        // SAFETY: `report` points to the locked state, valid for the call.
        // `ssmc_compressor_set_progress`'s contract makes `callback` safe to
        // call with `user_data` from this thread, and the lock held keeps
        // it to one call at a time.
        let code = unsafe { (host.callback)(host.user_data, report) };
        if code != SsCallbackStatus::Ok as i32 {
            self.stop.set(code);
        }
    }

    /// Starts `stage`, with `total` to do.
    fn start(&self, stage: SsmcStage, total: u64) {
        self.send(|state| *state = SsmcProgress { stage, done: 0, total });
    }

    /// Adds `amount` to what's done.
    fn advance(&self, amount: u64) {
        self.send(|state| state.done = state.done.saturating_add(amount));
    }

    /// Passes on the compressor's report.
    fn compress_progress(&self, progress: &Progress) {
        match *progress {
            Progress::GeneratingDictionary => self.start(SsmcStage::TrainingDictionary, 0),
            // The next report, Compressing, follows at once.
            Progress::DictionaryDone => {}
            Progress::Compressing { total_chunks } => {
                self.start(SsmcStage::Compressing, total_chunks);
            }
            Progress::ChunkCompressed => self.advance(1),
            Progress::Finalizing => self.start(SsmcStage::Finalizing, 0),
        }
    }
}

/// How the chunked files read their inputs.
type ReadFn = Box<dyn Fn(usize, u64, &mut [u8]) -> Result<(), FfiError> + Send + Sync>;

/// How the chunked files check for a stop between chunks.
type CancelledFn = Box<dyn Fn() -> bool + Send + Sync>;

/// The chunked files, in the hash width they were chunked with.
enum Chunked {
    U64(ChunkedFiles<u64, ReadFn, CancelledFn>),
    U128(ChunkedFiles<u128, ReadFn, CancelledFn>),
}

/// How far a compressor has got.
enum Stage {
    /// Not chunked, or its chunks were dropped by a failed call.
    New,
    Chunked(Chunked),
    /// Compressed. The prefix is only held, so the pointer to it that
    /// compressing gave stays valid until the compressor is freed.
    Compressed { _prefix: Vec<u8> },
}

/// A set of files being compressed into an SSMC archive. Get one from
/// `ssmc_compressor_new` and free it with `ssmc_compressor_free`.
///
/// Calls on one compressor must not overlap: it isn't thread-safe, and a
/// callback must not call into the compressor that called it.
pub struct SsmcCompressor {
    inputs: Vec<InputFile>,
    read: HostRead,
    progress: Option<HostProgress>,
    stop: Arc<Stop>,
    stage: Stage,
}

impl fmt::Debug for SsmcCompressor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stage = match self.stage {
            Stage::New => "new",
            Stage::Chunked(_) => "chunked",
            Stage::Compressed { .. } => "compressed",
        };
        f.debug_struct("SsmcCompressor")
            .field("inputs", &self.inputs.len())
            .field("stage", &stage)
            .finish_non_exhaustive()
    }
}

impl SsmcCompressor {
    /// Clears the last call's stop, at the start of a call.
    fn clear_stop(&self) {
        self.stop.0.store(0, Ordering::Relaxed);
    }

    /// A reporter for one call, after clearing the last call's stop.
    fn reporter(&self) -> Reporter {
        self.clear_stop();
        Reporter::new(self.progress, Arc::clone(&self.stop))
    }

    /// The status for a call's `result`: the one a progress callback
    /// stopped it with, if one did, or else the result's.
    fn finish<T>(&self, result: Result<T, SpriteShrinkError>) -> Result<T, SsStatus> {
        match (self.stop.status(), result) {
            (Some(status), Ok(_)) => Err(status),
            (Some(status), Err(err)) if err.is_cancelled() => Err(status),
            (_, result) => result.map_err(SsStatus::from),
        }
    }

    /// The status a progress callback stopped the call with, if one did.
    fn stopped(&self) -> Result<(), SsStatus> {
        self.stop.status().map_or(Ok(()), Err)
    }

    /// The total size of the inputs.
    fn input_size(&self) -> u64 {
        self.inputs.iter().map(|input| input.size).fold(0, u64::saturating_add)
    }

    fn chunk(&mut self, options: SsmcChunkOptions) -> Result<(), SsStatus> {
        if matches!(self.stage, Stage::Compressed { .. }) {
            return Err(SsStatus::OutOfOrder);
        }
        let storage = match options.storage {
            SSMC_STORAGE_MEMORY => ChunkStorage::Memory,
            SSMC_STORAGE_SOURCE => ChunkStorage::Source,
            _ => return Err(SsStatus::InvalidArgument),
        };
        if ![HASH_TYPE_XXH3_64, HASH_TYPE_XXH3_128].contains(&options.hash_type) {
            return Err(SsStatus::UnsupportedHashType);
        }
        /*Checked here too, so every option refused leaves the previous
        chunks in place.*/
        chunker_sizes(options.window_size)?;
        /*The previous chunks are dropped before chunking again, so two
        stores are never held at once.*/
        self.stage = Stage::New;

        let reporter = self.reporter();
        reporter.start(SsmcStage::Chunking, self.input_size());
        self.stopped()?;
        let chunk_options = ChunkOptions {
            window_size: options.window_size,
            worker_threads: options.worker_count,
            storage,
        };
        let host = self.read;
        let read: ReadFn = Box::new(move |input, offset, buf: &mut [u8]| host.read(input, offset, buf));
        let stop = Arc::clone(&self.stop);
        let cancelled: CancelledFn = Box::new(move || stop.status().is_some());
        let inputs = self.inputs.clone();
        let progress = |bytes| reporter.advance(bytes);

        let chunked = if options.hash_type == HASH_TYPE_XXH3_64 {
            chunk_files(inputs, read, cancelled, chunk_options, progress).map(Chunked::U64)
        } else {
            chunk_files(inputs, read, cancelled, chunk_options, progress).map(Chunked::U128)
        };
        self.stage = Stage::Chunked(self.finish(chunked)?);
        Ok(())
    }

    fn chunked(&self) -> Result<&Chunked, SsStatus> {
        match &self.stage {
            Stage::Chunked(chunked) => Ok(chunked),
            Stage::New | Stage::Compressed { .. } => Err(SsStatus::OutOfOrder),
        }
    }

    fn unique_size(&self) -> Result<u64, SsStatus> {
        Ok(match self.chunked()? {
            Chunked::U64(files) => files.unique_size(),
            Chunked::U128(files) => files.unique_size(),
        })
    }

    fn test_compression(
        &self,
        level: i32,
        dictionary_size: u64,
        workers: usize,
    ) -> Result<usize, SsStatus> {
        let chunked = self.chunked()?;
        self.clear_stop();
        let size = match chunked {
            Chunked::U64(files) => files.test_compression(level, dictionary_size, workers),
            Chunked::U128(files) => files.test_compression(level, dictionary_size, workers),
        };
        self.finish(size)
    }

    fn verify(&self, workers: usize) -> Result<(), SsStatus> {
        let chunked = self.chunked()?;
        let reporter = self.reporter();
        reporter.start(SsmcStage::Verifying, self.input_size());
        self.stopped()?;
        let progress = |bytes| reporter.advance(bytes);
        let verified = match chunked {
            Chunked::U64(files) => files.verify(workers, progress),
            Chunked::U128(files) => files.verify(workers, progress),
        };
        self.finish(verified)
    }

    fn compress(
        &mut self,
        options: SsmcCompressOptions,
        mut write: impl FnMut(&[u8]) -> Result<(), FfiError>,
    ) -> Result<SsmcCompressed, SsStatus> {
        self.chunked()?;
        /*Checked here too, before the chunks are used up, so a refused
        size leaves them in place.*/
        dictionary_capacity(options.dictionary_size).map_err(SsStatus::from)?;
        /*Compressing consumes the chunks, so the stage goes back to New
        unless it succeeds.*/
        let Stage::Chunked(chunked) = std::mem::replace(&mut self.stage, Stage::New) else {
            return Err(SsStatus::OutOfOrder);
        };
        let reporter = self.reporter();
        let progress = move |report: Progress| reporter.compress_progress(&report);
        /*The compressor only checks for a stop when it fetches more chunks,
        up to a thousand at a time, so the writes check too. The chunk whose
        report asked to stop is the last one written.*/
        let stop = Arc::clone(&self.stop);
        let write = move |data: &[u8]| {
            if stop.status().is_some() {
                return Err(FfiError::Cancelled);
            }
            write(data)
        };
        let compress_options = |hash_type| CompressOptions {
            compression_level: options.compression_level,
            dictionary_size: options.dictionary_size,
            optimize_dictionary: options.optimize_dictionary,
            worker_threads: options.worker_count,
            hash_type,
        };
        let compressed = match chunked {
            Chunked::U64(files) => {
                files.compress(compress_options(HASH_TYPE_XXH3_64), write, progress)
            }
            Chunked::U128(files) => {
                files.compress(compress_options(HASH_TYPE_XXH3_128), write, progress)
            }
        };
        let compressed = self.finish(compressed)?;
        let result = SsmcCompressed {
            prefix: compressed.prefix.as_ptr(),
            prefix_len: compressed.prefix.len(),
            dictionary_size: compressed.dictionary_size,
        };
        /*Moving the Vec into the stage doesn't move the bytes it points to,
        so `result.prefix` stays valid until the stage changes, which only
        freeing the compressor does: chunking and compressing refuse a
        compressed one.*/
        self.stage = Stage::Compressed { _prefix: compressed.prefix };
        Ok(result)
    }
}

/// Copies the inputs' names and sizes, checking each name.
///
/// # Safety
///
/// Each input's non-null `name` must point to a nul-terminated string.
unsafe fn copy_inputs(inputs: &[SsmcInput]) -> Result<Vec<InputFile>, SsStatus> {
    let mut names = HashSet::with_capacity(inputs.len());
    inputs.iter().map(|input| {
        if input.name.is_null() {
            return Err(SsStatus::NullArgument);
        }
        // SAFETY: `name` is non-null (checked above), and the caller
        // guarantees it points to a nul-terminated string, which is only
        // read here and copied.
        let name = unsafe { CStr::from_ptr(input.name) }
            .to_str()
            .map_err(|_not_utf8| SsStatus::InvalidName)?;
        check_entry_name(name)?;
        if !names.insert(name) {
            return Err(SsStatus::InvalidName);
        }
        Ok(InputFile { name: name.to_owned(), size: input.size })
    }).collect()
}

/// Borrows the compressor behind `compressor` for a call, or returns
/// `NullArgument`.
///
/// # Safety
///
/// A non-null `compressor` must come from `ssmc_compressor_new`, not have
/// been freed, and not be used by another call while the reference lives.
unsafe fn compressor_mut<'a>(
    compressor: *mut SsmcCompressor,
) -> Result<&'a mut SsmcCompressor, SsStatus> {
    // SAFETY: the caller guarantees a non-null `compressor` points to a
    // live `SsmcCompressor` boxed by `ssmc_compressor_new`, which no other
    // call is using.
    unsafe { compressor.as_mut() }.ok_or(SsStatus::NullArgument)
}

/// Borrows the compressor behind `compressor`, or returns `NullArgument`.
///
/// # Safety
///
/// A non-null `compressor` must come from `ssmc_compressor_new`, not have
/// been freed, and not be changed by another call while the reference
/// lives.
unsafe fn compressor_ref<'a>(
    compressor: *const SsmcCompressor,
) -> Result<&'a SsmcCompressor, SsStatus> {
    // SAFETY: the caller guarantees a non-null `compressor` points to a
    // live `SsmcCompressor` boxed by `ssmc_compressor_new`, which no other
    // call changes while it's borrowed.
    unsafe { compressor.as_ref() }.ok_or(SsStatus::NullArgument)
}

/// Turns a call's result into its status.
fn status(result: Result<(), SsStatus>) -> SsStatus {
    match result {
        Ok(()) => SsStatus::Ok,
        Err(status) => status,
    }
}

/// Starts compressing `input_count` files, read through `read`.
///
/// This copies the inputs' names and sizes and reads nothing. Then:
/// `ssmc_compressor_chunk`; optionally `ssmc_compressor_unique_size` and
/// `ssmc_compressor_test_compression` to tune settings, calling
/// `ssmc_compressor_chunk` again for another window size;
/// `ssmc_compressor_verify`; `ssmc_compressor_compress`; and
/// `ssmc_compressor_free`. `ssmc_compressor_set_progress` may be called at
/// any time between them.
///
/// The archive lists the files by name, not in this order. `read` is
/// called with each input's index in `inputs`.
///
/// # Returns
///
/// * `SS_STATUS_OK`, with the compressor written to `out_compressor`.
/// * `SS_STATUS_NULL_ARGUMENT` if `read`, `out_compressor`, an input's
///   `name`, or `inputs` with a nonzero `input_count`, is null.
/// * `SS_STATUS_INVALID_NAME` if a name isn't UTF-8, can't be a file name
///   in a folder, or is given twice.
///
/// # Safety
///
/// - `inputs` must point to `input_count` `SsmcInput`s, each `name` a
///   nul-terminated string. They're copied, so needn't outlive the call.
/// - `read` must be safe to call with `read_user_data` from any thread, at
///   the same time from several, until the compressor is freed, and must
///   write at most `length` bytes to `buffer`.
/// - `out_compressor` must be valid for writing one pointer.
/// - The compressor must be freed with `ssmc_compressor_free` exactly once.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmc_compressor_new(
    inputs: *const SsmcInput,
    input_count: usize,
    read: SsmcInputReadFn,
    read_user_data: *mut c_void,
    out_compressor: *mut *mut SsmcCompressor,
) -> SsStatus {
    let Some(read) = read else {
        return SsStatus::NullArgument;
    };
    if out_compressor.is_null() || (inputs.is_null() && input_count > 0) {
        return SsStatus::NullArgument;
    }
    let inputs: &[SsmcInput] = if input_count == 0 {
        &[]
    } else {
        // SAFETY: `inputs` is non-null (checked above), and the caller
        // guarantees it points to `input_count` `SsmcInput`s, only read
        // during this call.
        unsafe { slice::from_raw_parts(inputs, input_count) }
    };
    // SAFETY: the caller guarantees each non-null `name` is a
    // nul-terminated string.
    let inputs = match unsafe { copy_inputs(inputs) } {
        Ok(inputs) => inputs,
        Err(status) => return status,
    };
    let compressor = SsmcCompressor {
        inputs,
        read: HostRead { read, user_data: read_user_data },
        progress: None,
        stop: Arc::default(),
        stage: Stage::New,
    };
    // SAFETY: `out_compressor` is non-null (checked above), and the caller
    // guarantees it's valid for writing one pointer.
    unsafe { out_compressor.write(Box::into_raw(Box::new(compressor))) };
    SsStatus::Ok
}

/// Sets the callback that gets the compressor's progress reports, or
/// clears it if `callback` is null. Chunking, verifying and compressing
/// report; testing compression doesn't.
///
/// # Returns
///
/// `SS_STATUS_OK`, or `SS_STATUS_NULL_ARGUMENT` if `compressor` is null.
///
/// # Safety
///
/// - `compressor` must be a live compressor, not in use by another call,
///   including one whose callback is making this call.
/// - `callback` must be safe to call with `user_data` from any thread,
///   until the compressor is freed or the callback replaced. The library
///   never makes two calls at once.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmc_compressor_set_progress(
    compressor: *mut SsmcCompressor,
    callback: SsmcProgressFn,
    user_data: *mut c_void,
) -> SsStatus {
    // SAFETY: the caller guarantees `compressor` is null or a live
    // compressor no other call is using.
    let compressor = match unsafe { compressor_mut(compressor) } {
        Ok(compressor) => compressor,
        Err(status) => return status,
    };
    compressor.progress = callback.map(|callback| HostProgress { callback, user_data });
    SsStatus::Ok
}

/// Splits every input into chunks and keeps each unique chunk, as
/// `options` says, taking each file's SHA-512 for
/// `ssmc_compressor_verify`. Each input is read once from start to end.
///
/// It may be called again, for example with another window size; the
/// previous chunks are dropped first. An option it refuses leaves them in
/// place, but if chunking fails, the compressor has no chunks until it
/// succeeds.
///
/// # Returns
///
/// * `SS_STATUS_OK`.
/// * `SS_STATUS_NULL_ARGUMENT` if `compressor` is null.
/// * `SS_STATUS_OUT_OF_ORDER` if the compressor has compressed.
/// * `SS_STATUS_UNSUPPORTED_HASH_TYPE` or `SS_STATUS_INVALID_ARGUMENT` for
///   an unknown `hash_type` or `storage`.
/// * `SS_STATUS_INVALID_WINDOW_SIZE`.
/// * `SS_STATUS_CANCELLED` or `SS_STATUS_CALLBACK_ERROR` if the read or
///   progress callback returns that.
/// * `SS_STATUS_INTERNAL_ERROR` if a thread can't be started.
///
/// # Safety
///
/// `compressor` must be a live compressor, not in use by another call,
/// including one whose callback is making this call.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmc_compressor_chunk(
    compressor: *mut SsmcCompressor,
    options: SsmcChunkOptions,
) -> SsStatus {
    // SAFETY: the caller guarantees `compressor` is null or a live
    // compressor no other call is using.
    let compressor = match unsafe { compressor_mut(compressor) } {
        Ok(compressor) => compressor,
        Err(status) => return status,
    };
    status(compressor.chunk(options))
}

/// Writes the total size in bytes of the unique chunks to `out_size`.
///
/// # Returns
///
/// `SS_STATUS_OK`, `SS_STATUS_NULL_ARGUMENT` if a pointer is null, or
/// `SS_STATUS_OUT_OF_ORDER` if the compressor isn't chunked.
///
/// # Safety
///
/// `compressor` must be a live compressor, not being changed by another
/// call, including one whose callback is making this call. `out_size` must
/// be valid for writing one `uint64_t`.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmc_compressor_unique_size(
    compressor: *const SsmcCompressor,
    out_size: *mut u64,
) -> SsStatus {
    if out_size.is_null() {
        return SsStatus::NullArgument;
    }
    // SAFETY: the caller guarantees `compressor` is null or a live
    // compressor no other call is changing.
    let compressor = match unsafe { compressor_ref(compressor) } {
        Ok(compressor) => compressor,
        Err(status) => return status,
    };
    status(compressor.unique_size().map(|size| {
        // SAFETY: `out_size` is non-null (checked above), and the caller
        // guarantees it's valid for writing one `u64`.
        unsafe { out_size.write(size) };
    }))
}

/// Estimates the archive's compressed size with a dictionary of
/// `dictionary_size` bytes, for choosing a window size (chunking again for
/// each) or a dictionary size. It trains a dictionary and compresses every
/// chunk at `level`, capped at 7, keeping only the sizes.
///
/// `worker_count` is how many threads compress, 0 for one per core.
///
/// # Returns
///
/// * `SS_STATUS_OK`, with the estimate written to `out_size`.
/// * `SS_STATUS_NULL_ARGUMENT` if a pointer is null.
/// * `SS_STATUS_OUT_OF_ORDER` if the compressor isn't chunked.
/// * `SS_STATUS_INVALID_ARGUMENT` if `dictionary_size` is more than
///   `MAX_DICTIONARY_SIZE`.
/// * `SS_STATUS_VERIFICATION_FAILED` if, with `SSMC_STORAGE_SOURCE`, an
///   input reads back different.
/// * `SS_STATUS_CANCELLED` or `SS_STATUS_CALLBACK_ERROR` if the read
///   callback returns that.
/// * `SS_STATUS_DICTIONARY_FAILED`, `SS_STATUS_COMPRESSION_FAILED` or
///   `SS_STATUS_INTERNAL_ERROR`.
///
/// # Safety
///
/// `compressor` must be a live compressor, not being changed by another
/// call, including one whose callback is making this call. `out_size` must
/// be valid for writing one `size_t`.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmc_compressor_test_compression(
    compressor: *mut SsmcCompressor,
    level: i32,
    dictionary_size: u64,
    worker_count: usize,
    out_size: *mut usize,
) -> SsStatus {
    if out_size.is_null() {
        return SsStatus::NullArgument;
    }
    // SAFETY: the caller guarantees `compressor` is null or a live
    // compressor no other call is changing.
    let compressor = match unsafe { compressor_ref(compressor) } {
        Ok(compressor) => compressor,
        Err(status) => return status,
    };
    let estimate = compressor.test_compression(level, dictionary_size, worker_count);
    status(estimate.map(|size| {
        // SAFETY: `out_size` is non-null (checked above), and the caller
        // guarantees it's valid for writing one `usize`.
        unsafe { out_size.write(size) };
    }))
}

/// Rebuilds every file from the unique chunks and checks it against the
/// SHA-512 taken while it was chunked, on up to `worker_count` threads (0
/// for one per core). Two different chunks with the same hash would make a
/// file rebuild wrong; this stops that reaching the archive. It's
/// optional, but recommended.
///
/// # Returns
///
/// * `SS_STATUS_OK`.
/// * `SS_STATUS_NULL_ARGUMENT` if `compressor` is null.
/// * `SS_STATUS_OUT_OF_ORDER` if the compressor isn't chunked.
/// * `SS_STATUS_VERIFICATION_FAILED` if a file doesn't rebuild, or, with
///   `SSMC_STORAGE_SOURCE`, an input reads back different.
/// * `SS_STATUS_CANCELLED` or `SS_STATUS_CALLBACK_ERROR` if the read or
///   progress callback returns that.
/// * `SS_STATUS_INTERNAL_ERROR` if a thread can't be started.
///
/// # Safety
///
/// `compressor` must be a live compressor, not in use by another call,
/// including one whose callback is making this call.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmc_compressor_verify(
    compressor: *mut SsmcCompressor,
    worker_count: usize,
) -> SsStatus {
    // SAFETY: the caller guarantees `compressor` is null or a live
    // compressor no other call is changing.
    let compressor = match unsafe { compressor_ref(compressor) } {
        Ok(compressor) => compressor,
        Err(status) => return status,
    };
    status(compressor.verify(worker_count))
}

/// Trains the dictionary, compresses every unique chunk, and passes the
/// compressed data to `write` in order, on the calling thread. Then it
/// builds the archive's prefix, written to `out` with the dictionary's
/// size. The archive is the prefix followed by everything `write` was
/// given.
///
/// This uses up the chunks. After it succeeds, only
/// `ssmc_compressor_free` may follow, which frees the prefix too. After it
/// fails, the compressor needs `ssmc_compressor_chunk` again before
/// anything else, unless the status is `SS_STATUS_NULL_ARGUMENT`,
/// `SS_STATUS_OUT_OF_ORDER` or `SS_STATUS_INVALID_ARGUMENT`, which leave
/// the chunks in place. On any status but `SS_STATUS_OK`, what `write` was
/// given is incomplete.
///
/// # Returns
///
/// * `SS_STATUS_OK`.
/// * `SS_STATUS_NULL_ARGUMENT` if `compressor`, `write` or `out` is null.
/// * `SS_STATUS_OUT_OF_ORDER` if the compressor isn't chunked.
/// * `SS_STATUS_INVALID_ARGUMENT` if `options.dictionary_size` is more than
///   `MAX_DICTIONARY_SIZE`.
/// * `SS_STATUS_VERIFICATION_FAILED` if, with `SSMC_STORAGE_SOURCE`, an
///   input reads back different.
/// * `SS_STATUS_CANCELLED` or `SS_STATUS_CALLBACK_ERROR` if `write`, the
///   read callback or the progress callback returns that.
/// * `SS_STATUS_ARCHIVE_TOO_LARGE` if the files or their metadata are more
///   than the format can hold.
/// * `SS_STATUS_DICTIONARY_FAILED`, `SS_STATUS_COMPRESSION_FAILED` or
///   `SS_STATUS_INTERNAL_ERROR`.
///
/// # Safety
///
/// - `compressor` must be a live compressor, not in use by another call,
///   including one whose callback is making this call.
/// - `write` must be safe to call with `write_user_data` on the calling
///   thread, and must only read the `length` bytes it's given.
/// - `out` must be valid for writing one `SsmcCompressed`.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmc_compressor_compress(
    compressor: *mut SsmcCompressor,
    options: SsmcCompressOptions,
    write: SsmcWriteFn,
    write_user_data: *mut c_void,
    out: *mut SsmcCompressed,
) -> SsStatus {
    let Some(write) = write else {
        return SsStatus::NullArgument;
    };
    if out.is_null() {
        return SsStatus::NullArgument;
    }
    // SAFETY: the caller guarantees `compressor` is null or a live
    // compressor no other call is using.
    let compressor = match unsafe { compressor_mut(compressor) } {
        Ok(compressor) => compressor,
        Err(status) => return status,
    };
    let write_data = |data: &[u8]| {
        // SAFETY: `data` is a live slice of `data.len()` bytes for the call,
        // and never null (a slice's pointer isn't, even when empty). The
        // contract above makes `write` safe to call with `write_user_data`
        // on this thread, the one that called this function.
        let code = unsafe { write(write_user_data, data.as_ptr(), data.len()) };
        FfiError::check(code)
    };
    status(compressor.compress(options, write_data).map(|compressed| {
        // SAFETY: `out` is non-null (checked above), and the caller
        // guarantees it's valid for writing one `SsmcCompressed`.
        unsafe { out.write(compressed) };
    }))
}

/// Frees a compressor, and the prefix it gave. A null `compressor` is
/// ignored.
///
/// # Safety
///
/// A non-null `compressor` must come from `ssmc_compressor_new`, not have
/// been freed already, and not be used afterwards, nor while this runs. It
/// must not be in use by another call either, including one whose callback
/// is making this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ssmc_compressor_free(compressor: *mut SsmcCompressor) {
    if !compressor.is_null() {
        // SAFETY: `compressor` is non-null (checked above), and the caller
        // guarantees it's a pointer `ssmc_compressor_new` made with
        // `Box::into_raw`, not freed yet and not used again.
        drop(unsafe { Box::from_raw(compressor) });
    }
}
