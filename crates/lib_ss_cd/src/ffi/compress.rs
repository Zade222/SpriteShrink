//! Compressing discs into an SSMD archive through the compressor handle.

use std::{
    ffi::{CStr, CString, c_char, c_void},
    fmt, slice,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicI32, Ordering},
    },
};

use sprite_shrink::{
    HASH_TYPE_XXH3_64, HASH_TYPE_XXH3_128, MAX_WINDOW_SIZE, MIN_WINDOW_SIZE,
    ChunkOptions, ChunkStorage, CompressOptions, IsCancelled, Progress,
    ffi::{
        SS_STORAGE_MEMORY, SS_STORAGE_SOURCE, SsArchiveWriteFn,
        SsCallbackStatus, SsChunkOptions, SsCompressOptions, SsCompressed,
        SsProgress, SsProgressFn, SsStage, SsStatus,
        decode_dictionary_training,
    },
};

use crate::{
    compress::{
        AnalysedDiscs, ChunkedDiscs, DiscInput, SsmdProgress, analyse_discs,
        check_disc_names, dictionary_size_fits, parse_cue_sheet, sector_counts,
    },
    ffi::status::FfiError,
    lib_error_handling::SpriteShrinkCDError,
};

/// One disc to compress.
///
/// * `name`: The disc's name in the archive, UTF-8 ending in a nul byte,
///   usually its CUE file's name without `.cue`, such as `Game (USA)`. The
///   archive stores it as `<name>.bin`, which must be usable as a file name
///   in a folder, and it must differ from every other disc's, ignoring
///   case.
/// * `cue_sheet`: The disc's CUE sheet, ending in a nul byte. Text that
///   isn't UTF-8, as sheets saved as Shift-JIS or Windows-1252 may hold in
///   their TITLE or PERFORMER lines, is read with U+FFFD in its place.
/// * `collection_id`: The group the disc belongs to, such as the discs of
///   one game, numbered from 0. 255 means the disc is in none.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SsmdDiscInput {
    pub name: *const c_char,
    pub cue_sheet: *const c_char,
    pub collection_id: u8,
}

/// Writes the size in bytes of file `file` of disc `disc` to `out_size`.
/// Discs are numbered as `ssmd_compressor_new` was given them, and files
/// in the order the disc's CUE sheet lists them. `name` is the file's name
/// as its `FILE` line gives it, a path relative to the CUE file's folder,
/// valid only for the call.
///
/// It returns `SS_CALLBACK_STATUS_OK`, or another value to fail
/// `ssmd_compressor_new`: `SS_CALLBACK_STATUS_CANCELLED` to cancel it,
/// anything else for an error. It's called during `ssmd_compressor_new`
/// only, on the thread that called it, once per file, in order.
//
// `Option` so a null pointer from C is a `None` to check, not undefined
// behaviour; cbindgen writes it as a plain function pointer. It spells the
// signature out, as cbindgen doesn't follow an alias inside `Option`.
pub type SsmdFileSizeFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        disc: usize,
        file: usize,
        name: *const c_char,
        out_size: *mut u64,
    ) -> i32,
>;

/// [`SsmdFileSizeFn`] once checked not to be null.
type FileSizeCallback = unsafe extern "C" fn(
    user_data: *mut c_void,
    disc: usize,
    file: usize,
    name: *const c_char,
    out_size: *mut u64,
) -> i32;

/// Fills `buffer` with the `length` bytes of file `file` of disc `disc`,
/// numbered as for `SsmdFileSizeFn`, starting `offset` bytes into the
/// file.
///
/// It must fill all `length` bytes and return `SS_CALLBACK_STATUS_OK`, or
/// return another value to fail the operation:
/// `SS_CALLBACK_STATUS_CANCELLED` to cancel it, anything else for an error.
///
/// The library calls it from several threads at once, so it must be
/// thread-safe and read at the offset it's given, not from a shared file
/// position.
//
// See `SsmdFileSizeFn` for why this is an `Option`.
pub type SsmdDiscReadFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        disc: usize,
        file: usize,
        offset: u64,
        buffer: *mut u8,
        length: usize,
    ) -> i32,
>;

/// [`SsmdDiscReadFn`] once checked not to be null.
type DiscReadCallback = unsafe extern "C" fn(
    user_data: *mut c_void,
    disc: usize,
    file: usize,
    offset: u64,
    buffer: *mut u8,
    length: usize,
) -> i32;

/// [`SsProgressFn`] once checked not to be null.
type ProgressCallback = unsafe extern "C" fn(
    user_data: *mut c_void,
    progress: *const SsProgress,
) -> i32;

/// The host's disc read callback and its user data.
#[derive(Clone, Copy)]
struct HostRead {
    read: DiscReadCallback,
    user_data: *mut c_void,
}

// SAFETY: `ssmd_compressor_new`'s contract makes `read` safe to call with
// `user_data` from any thread, at the same time from several, until the
// compressor is freed. `HostRead` only passes the pointer to it.
unsafe impl Send for HostRead {}

// SAFETY: sharing `HostRead` only lets several threads call `read` with
// `user_data` at once. `ssmd_compressor_new`'s contract makes that safe:
// `read` must be callable from any thread, by several at the same time,
// until the compressor is freed.
unsafe impl Sync for HostRead {}

impl HostRead {
    /// Fills `buf` with file `file` of disc `disc` from `offset`.
    fn read(
        self,
        disc: usize,
        file: usize,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<(), FfiError> {
        // SAFETY: `buf` is `buf.len()` writable bytes for the whole call.
        // `ssmd_compressor_new`'s contract makes `read` safe to call with
        // `user_data` from this thread, writing at most `length` bytes.
        let code = unsafe {
            (self.read)(
                self.user_data,
                disc,
                file,
                offset,
                buf.as_mut_ptr(),
                buf.len(),
            )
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

// SAFETY: moving `HostProgress` to another thread only lets `callback` be
// called with `user_data` from there. `ssmd_compressor_set_progress`'s
// contract makes that safe from any thread, until the compressor is freed
// or the callback replaced. It's deliberately not `Sync`: `Reporter` keeps
// it inside its lock, so only one thread at a time can reach `callback`.
unsafe impl Send for HostProgress {}

/// Why a callback stopped the current call: 0 while nothing has, otherwise
/// the code a progress callback returned. Shared with the `cancelled` check
/// the chunked discs keep, which outlives any one call.
#[derive(Debug, Default)]
struct Stop(AtomicI32);

impl Stop {
    /// Records `code` if nothing has stopped the call yet.
    fn set(&self, code: i32) {
        let _first = self.0.compare_exchange(
            0,
            code,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    /// The status a callback stopped the call with, if one did.
    fn status(&self) -> Option<SsStatus> {
        match self.0.load(Ordering::Relaxed) {
            0 => None,
            code => Some(
                FfiError::check(code)
                    .map_or_else(SsStatus::from, |()| SsStatus::Ok),
            ),
        }
    }
}

/// Each stage's report so far, `done` and `total`.
#[derive(Debug, Default)]
struct Counts {
    classifying: (u64, u64),
    chunking: (u64, u64),
    verifying: (u64, u64),
    compressing_audio: (u64, u64),
    training_dictionary: (u64, u64),
    compressing: (u64, u64),
    finalizing: (u64, u64),
}

impl Counts {
    /// `stage`'s count. Every stage is listed, so a stage added to
    /// `SsStage` doesn't compile until it has a count.
    fn of(&mut self, stage: SsStage) -> &mut (u64, u64) {
        match stage {
            SsStage::Classifying => &mut self.classifying,
            SsStage::Chunking => &mut self.chunking,
            SsStage::Verifying => &mut self.verifying,
            SsStage::CompressingAudio => &mut self.compressing_audio,
            SsStage::TrainingDictionary => &mut self.training_dictionary,
            SsStage::Compressing => &mut self.compressing,
            SsStage::Finalizing => &mut self.finalizing,
        }
    }
}

/// Reports one call's progress to the host, one report at a time.
///
/// Discs are classified and chunked in parallel, so those two stages report
/// in turn; each keeps its own count. The host's callback is kept inside
/// the lock, so it can only be called with the lock held.
struct Reporter {
    /// The callback and each stage's count, or `None` without a callback.
    /// Held while the host's callback runs.
    host: Option<Mutex<(HostProgress, Counts)>>,
    stop: Arc<Stop>,
}

impl Reporter {
    fn new(host: Option<HostProgress>, stop: Arc<Stop>) -> Self {
        Self {
            host: host.map(|host| Mutex::new((host, Counts::default()))),
            stop,
        }
    }

    /// Changes `stage`'s count with `update` and sends it, unless the host
    /// has asked to stop.
    fn send(&self, stage: SsStage, update: impl FnOnce(&mut (u64, u64))) {
        let Some(host) = &self.host else {
            return;
        };
        // A poisoned lock only means a report panicked, and the panic
        // aborts the process.
        let mut guard = host.lock().unwrap_or_else(PoisonError::into_inner);
        /*Checked under the lock, so no report follows the one that asked
        to stop.*/
        if self.stop.status().is_some() {
            return;
        }
        let (host, counts) = &mut *guard;
        let count = counts.of(stage);
        update(count);
        let report = SsProgress { stage, done: count.0, total: count.1 };
        // SAFETY: `report` lives on this stack frame for the whole call.
        // `ssmd_compressor_set_progress`'s contract makes `callback` safe to
        // call with `user_data` from this thread, one call at a time, and
        // the lock held, the only way to reach `callback`, keeps it to that.
        let code =
            unsafe { (host.callback)(host.user_data, &raw const report) };
        if code != SsCallbackStatus::Ok as i32 {
            self.stop.set(code);
        }
    }

    /// Starts `stage`, with `total` to do.
    fn start(&self, stage: SsStage, total: u64) {
        self.send(stage, |count| *count = (0, total));
    }

    /// Adds `amount` to what `stage` has done.
    fn advance(&self, stage: SsStage, amount: u64) {
        self.send(stage, |count| count.0 = count.0.saturating_add(amount));
    }

    /// Passes on the disc compressor's report.
    fn compress_progress(&self, progress: &SsmdProgress) {
        match progress {
            SsmdProgress::Audio { total_blocks } => {
                self.start(SsStage::CompressingAudio, *total_blocks);
            }
            SsmdProgress::AudioBlockCompressed => {
                self.advance(SsStage::CompressingAudio, 1);
            }
            SsmdProgress::Data(Progress::GeneratingDictionary) => {
                self.start(SsStage::TrainingDictionary, 0);
            }
            // The next report, Compressing, follows at once.
            SsmdProgress::Data(Progress::DictionaryDone) => {}
            SsmdProgress::Data(Progress::Compressing { total_chunks }) => {
                self.start(SsStage::Compressing, *total_chunks);
            }
            SsmdProgress::Data(Progress::ChunkCompressed) => {
                self.advance(SsStage::Compressing, 1);
            }
            SsmdProgress::Data(Progress::Finalizing) => {
                self.start(SsStage::Finalizing, 0);
            }
        }
    }
}

/// How the chunked discs read their files.
type ReadFn = Box<
    dyn Fn(usize, usize, u64, &mut [u8]) -> Result<(), FfiError> + Send + Sync,
>;

/// How the chunked discs check for a stop between chunks.
type CancelledFn = Box<dyn Fn() -> bool + Send + Sync>;

/// The chunked discs, in the hash width they were chunked with.
enum Chunked {
    U64(ChunkedDiscs<u64, ReadFn, CancelledFn>),
    U128(ChunkedDiscs<u128, ReadFn, CancelledFn>),
}

/// How far a compressor has got.
enum Stage {
    /// Not chunked, or its chunks were dropped by a failed call.
    New,
    Chunked(Chunked),
    /// Compressed. The prefix is only held, so the pointer to it that
    /// compressing gave stays valid until the compressor is freed.
    Compressed {
        _prefix: Vec<u8>,
    },
}

/// A set of discs being compressed into an SSMD archive. Get one from
/// `ssmd_compressor_new` and free it with `ssmd_compressor_free`.
///
/// Calls on one compressor must not overlap: it isn't thread-safe, and a
/// callback must not call into the compressor that called it.
pub struct SsmdCompressor {
    discs: Vec<DiscInput>,
    read: HostRead,
    progress: Option<HostProgress>,
    stop: Arc<Stop>,
    /// The discs' classification, from the first chunking that got that
    /// far. It doesn't depend on the window size, so chunking again reuses
    /// it. Dropped when compressing starts.
    analysed: Option<AnalysedDiscs<ReadFn, CancelledFn>>,
    stage: Stage,
}

impl fmt::Debug for SsmdCompressor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stage = match self.stage {
            Stage::New => "new",
            Stage::Chunked(_) => "chunked",
            Stage::Compressed { .. } => "compressed",
        };
        f.debug_struct("SsmdCompressor")
            .field("discs", &self.discs.len())
            .field("stage", &stage)
            .finish_non_exhaustive()
    }
}

impl SsmdCompressor {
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
    fn finish<T>(
        &self,
        result: Result<T, SpriteShrinkCDError>,
    ) -> Result<T, SsStatus> {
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

    /// The total size of the discs' files.
    fn disc_size(&self) -> u64 {
        self.discs
            .iter()
            .flat_map(|disc| disc.file_sizes.iter())
            .fold(0, |total, &size| total.saturating_add(size))
    }

    fn chunk(&mut self, options: SsChunkOptions) -> Result<(), SsStatus> {
        if matches!(self.stage, Stage::Compressed { .. }) {
            return Err(SsStatus::OutOfOrder);
        }
        let storage = match options.storage {
            SS_STORAGE_MEMORY => ChunkStorage::Memory,
            SS_STORAGE_SOURCE => ChunkStorage::Source,
            _ => return Err(SsStatus::InvalidArgument),
        };
        if ![HASH_TYPE_XXH3_64, HASH_TYPE_XXH3_128].contains(&options.hash_type)
        {
            return Err(SsStatus::UnsupportedHashType);
        }
        /*Checked here too, so every option refused leaves the previous
        chunks in place.*/
        if !(MIN_WINDOW_SIZE..=MAX_WINDOW_SIZE).contains(&options.window_size) {
            return Err(SsStatus::InvalidWindowSize);
        }
        /*The previous chunks are dropped before chunking again, so two
        stores are never held at once.*/
        self.stage = Stage::New;

        let reporter = self.reporter();
        let size = self.disc_size();
        let analysed = if let Some(analysed) = self.analysed.take() {
            analysed
        } else {
            reporter.start(SsStage::Classifying, size);
            self.stopped()?;
            let host = self.read;
            let read: ReadFn =
                Box::new(move |disc, file, offset, buf: &mut [u8]| {
                    host.read(disc, file, offset, buf)
                });
            let stop = Arc::clone(&self.stop);
            let cancelled: CancelledFn =
                Box::new(move || stop.status().is_some());
            let analysed = analyse_discs(
                self.discs.clone(),
                read,
                cancelled,
                options.worker_count,
                |bytes| reporter.advance(SsStage::Classifying, bytes),
            );
            self.finish(analysed)?
        };
        /*Put back before anything else can fail, so it's kept for the next
        call whatever happens to this one.*/
        let analysed = self.analysed.insert(analysed);

        reporter.start(SsStage::Chunking, size);
        /*`self.stop` directly: `self.stopped()` would borrow all of `self`
        while `analysed` borrows one field of it.*/
        if let Some(status) = self.stop.status() {
            return Err(status);
        }
        let chunk_options = ChunkOptions {
            window_size: options.window_size,
            worker_threads: options.worker_count,
            storage,
        };
        let progress = |bytes| reporter.advance(SsStage::Chunking, bytes);
        let chunked = if options.hash_type == HASH_TYPE_XXH3_64 {
            analysed.chunk(chunk_options, progress).map(Chunked::U64)
        } else {
            analysed.chunk(chunk_options, progress).map(Chunked::U128)
        };
        self.stage = Stage::Chunked(self.finish(chunked)?);
        Ok(())
    }

    fn test_compression(
        &mut self,
        level: i32,
        dictionary_size: u64,
        workers: usize,
    ) -> Result<u64, SsStatus> {
        let chunked = self.chunked()?;
        self.clear_stop();
        let size = match chunked {
            Chunked::U64(discs) => {
                discs.test_compression(level, dictionary_size, workers)
            }
            Chunked::U128(discs) => {
                discs.test_compression(level, dictionary_size, workers)
            }
        };
        self.finish(size)
    }

    fn chunked(&self) -> Result<&Chunked, SsStatus> {
        match &self.stage {
            Stage::Chunked(chunked) => Ok(chunked),
            Stage::New | Stage::Compressed { .. } => Err(SsStatus::OutOfOrder),
        }
    }

    fn unique_size(&self) -> Result<u64, SsStatus> {
        Ok(match self.chunked()? {
            Chunked::U64(discs) => discs.unique_size(),
            Chunked::U128(discs) => discs.unique_size(),
        })
    }

    fn verify(&mut self, workers: usize) -> Result<(), SsStatus> {
        let chunked = self.chunked()?;
        let total = match chunked {
            Chunked::U64(discs) => {
                discs.toc().iter().map(|entry| entry.uncompressed_size).sum()
            }
            Chunked::U128(discs) => {
                discs.toc().iter().map(|entry| entry.uncompressed_size).sum()
            }
        };
        let reporter = self.reporter();
        reporter.start(SsStage::Verifying, total);
        self.stopped()?;
        let progress = |bytes| reporter.advance(SsStage::Verifying, bytes);
        let verified = match chunked {
            Chunked::U64(discs) => discs.verify(workers, progress),
            Chunked::U128(discs) => discs.verify(workers, progress),
        };
        self.finish(verified)
    }

    fn compress(
        &mut self,
        options: SsCompressOptions,
        mut write: impl FnMut(&[u8]) -> Result<(), FfiError>,
    ) -> Result<SsCompressed, SsStatus> {
        self.chunked()?;
        /*Checked here too, before the chunks are used up, so a refused
        size or level leaves them in place.*/
        if !dictionary_size_fits(options.dictionary_size) {
            return Err(SsStatus::InvalidArgument);
        }
        let dictionary_training =
            decode_dictionary_training(options.dictionary_training)?;
        /*Compressing consumes the chunks, so the stage goes back to New
        unless it succeeds.*/
        let Stage::Chunked(chunked) =
            std::mem::replace(&mut self.stage, Stage::New)
        else {
            return Err(SsStatus::OutOfOrder);
        };
        /*A compressed compressor can't chunk again.*/
        self.analysed = None;
        let reporter = self.reporter();
        let progress =
            move |report: SsmdProgress| reporter.compress_progress(&report);
        /*The compressors only check for a stop when they fetch more chunks
        or blocks, so the writes check too. The block or chunk whose report
        asked to stop is the last one written.*/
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
            dictionary_training,
            worker_threads: options.worker_count,
            hash_type,
        };
        let compressed = match chunked {
            Chunked::U64(discs) => discs.compress(
                compress_options(HASH_TYPE_XXH3_64),
                write,
                progress,
            ),
            Chunked::U128(discs) => discs.compress(
                compress_options(HASH_TYPE_XXH3_128),
                write,
                progress,
            ),
        };
        let compressed = self.finish(compressed)?;
        let result = SsCompressed {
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

/// Parses each disc's CUE sheet and checks its name, then asks `size` for
/// the size of each of its files, in order.
///
/// # Safety
///
/// Each disc's non-null `name` and `cue_sheet` must point to nul-terminated
/// strings. `size` must be safe to call with `user_data` on this thread.
unsafe fn read_discs(
    discs: &[SsmdDiscInput],
    size: FileSizeCallback,
    user_data: *mut c_void,
) -> Result<Vec<DiscInput>, SsStatus> {
    let mut sheets = Vec::with_capacity(discs.len());
    for disc in discs {
        if disc.name.is_null() || disc.cue_sheet.is_null() {
            return Err(SsStatus::NullArgument);
        }
        // SAFETY: `name` is non-null (checked above), and the caller
        // guarantees it points to a nul-terminated string, which is only
        // read here and copied.
        let name = unsafe { CStr::from_ptr(disc.name) }
            .to_str()
            .map_err(|_not_utf8| SsStatus::InvalidName)?;
        // SAFETY: `cue_sheet` is non-null (checked above), and the caller
        // guarantees it points to a nul-terminated string, which is only
        // read here and copied.
        let text = unsafe { CStr::from_ptr(disc.cue_sheet) }.to_string_lossy();
        let sheet = parse_cue_sheet(name, &text).map_err(SsStatus::from)?;
        sheets.push(DiscInput {
            sheet,
            file_sizes: Vec::new(),
            collection_id: disc.collection_id,
        });
    }
    /*Every name is checked before the host is asked for any file.*/
    check_disc_names(&sheets).map_err(SsStatus::from)?;

    for (index, disc) in sheets.iter_mut().enumerate() {
        let mut sizes = Vec::with_capacity(disc.sheet.files.len());
        for (file, entry) in disc.sheet.files.iter().enumerate() {
            /*The name came from a nul-terminated string, so holds no nul.*/
            let name = CString::new(entry.name.as_str())
                .map_err(|_nul| SsStatus::InvalidCueSheet)?;
            let mut file_size = 0_u64;
            // SAFETY: `name` is a nul-terminated string and `file_size` a
            // `u64`, both live for the whole call. The caller guarantees
            // `size` is safe to call with `user_data` on this thread.
            let code = unsafe {
                size(user_data, index, file, name.as_ptr(), &raw mut file_size)
            };
            FfiError::check(code)?;
            sizes.push(file_size);
        }
        disc.file_sizes = sizes;
        sector_counts(disc).map_err(SsStatus::from)?;
    }
    Ok(sheets)
}

/// Borrows the compressor behind `compressor` for a call, or returns
/// `NullArgument`.
///
/// # Safety
///
/// A non-null `compressor` must come from `ssmd_compressor_new`, not have
/// been freed, and not be used by another call while the reference lives.
unsafe fn compressor_mut<'a>(
    compressor: *mut SsmdCompressor,
) -> Result<&'a mut SsmdCompressor, SsStatus> {
    // SAFETY: the caller guarantees a non-null `compressor` points to a
    // live `SsmdCompressor` boxed by `ssmd_compressor_new`, which no other
    // call is using.
    unsafe { compressor.as_mut() }.ok_or(SsStatus::NullArgument)
}

/// Borrows the compressor behind `compressor`, or returns `NullArgument`.
///
/// # Safety
///
/// A non-null `compressor` must come from `ssmd_compressor_new`, not have
/// been freed, and not be changed by another call while the reference
/// lives.
unsafe fn compressor_ref<'a>(
    compressor: *const SsmdCompressor,
) -> Result<&'a SsmdCompressor, SsStatus> {
    // SAFETY: the caller guarantees a non-null `compressor` points to a
    // live `SsmdCompressor` boxed by `ssmd_compressor_new`, which no other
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

/// Starts compressing `disc_count` discs, whose files are read through
/// `read`.
///
/// This parses each disc's CUE sheet, checks the names, and calls `size`
/// once for each file each sheet names, in order. It reads no disc data.
/// Then: `ssmd_compressor_chunk`; optionally `ssmd_compressor_unique_size`
/// and `ssmd_compressor_test_compression` to tune settings, calling
/// `ssmd_compressor_chunk` again for another window size;
/// `ssmd_compressor_verify`; `ssmd_compressor_compress`; and
/// `ssmd_compressor_free`. `ssmd_compressor_set_progress` may be called at
/// any time between them.
///
/// The archive lists the discs by name, not in this order. `size` and
/// `read` are called with each disc's index in `discs`.
///
/// # Returns
///
/// * `SS_STATUS_OK`, with the compressor written to `out_compressor`.
/// * `SS_STATUS_NULL_ARGUMENT` if `size`, `read`, `out_compressor`, a
///   disc's `name` or `cue_sheet`, or `discs` with a nonzero `disc_count`,
///   is null.
/// * `SS_STATUS_INVALID_CUE_SHEET` if a CUE sheet can't be parsed.
/// * `SS_STATUS_INVALID_NAME` if a name isn't UTF-8 or can't be a file
///   name in a folder, two names are the same ignoring case, or a GD-ROM or
///   disc with sessions, which is only extracted as its original files,
///   has a file that can't be written back under its name.
/// * `SS_STATUS_INVALID_ARGUMENT` if a file isn't a whole number of
///   2352-byte sectors, or a disc's files hold more sectors than a disc
///   can.
/// * `SS_STATUS_CANCELLED` or `SS_STATUS_CALLBACK_ERROR` if `size`
///   returns that.
///
/// # Safety
///
/// - `discs` must point to `disc_count` `SsmdDiscInput`s, each `name` and
///   `cue_sheet` a nul-terminated string. They're copied, so needn't
///   outlive the call.
/// - `size` must be safe to call with `user_data` on the calling thread,
///   and must write one `uint64_t` to `out_size`.
/// - `read` must be safe to call with `user_data` from any thread, at the
///   same time from several, until the compressor is freed, and must write
///   at most `length` bytes to `buffer`.
/// - `out_compressor` must be valid for writing one pointer.
/// - The compressor must be freed with `ssmd_compressor_free` exactly once.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_compressor_new(
    discs: *const SsmdDiscInput,
    disc_count: usize,
    size: SsmdFileSizeFn,
    read: SsmdDiscReadFn,
    user_data: *mut c_void,
    out_compressor: *mut *mut SsmdCompressor,
) -> SsStatus {
    let (Some(size), Some(read)) = (size, read) else {
        return SsStatus::NullArgument;
    };
    if out_compressor.is_null() || (discs.is_null() && disc_count > 0) {
        return SsStatus::NullArgument;
    }
    let discs: &[SsmdDiscInput] = if disc_count == 0 {
        &[]
    } else {
        // SAFETY: `discs` is non-null (checked above), and the caller
        // guarantees it points to `disc_count` `SsmdDiscInput`s, only read
        // during this call.
        unsafe { slice::from_raw_parts(discs, disc_count) }
    };
    // SAFETY: the caller guarantees each non-null `name` and `cue_sheet`
    // is a nul-terminated string, and that `size` is safe to call with
    // `user_data` on this thread.
    let discs = match unsafe { read_discs(discs, size, user_data) } {
        Ok(discs) => discs,
        Err(status) => return status,
    };
    let compressor = SsmdCompressor {
        discs,
        read: HostRead { read, user_data },
        progress: None,
        stop: Arc::default(),
        analysed: None,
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
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_compressor_set_progress(
    compressor: *mut SsmdCompressor,
    callback: SsProgressFn,
    user_data: *mut c_void,
) -> SsStatus {
    // SAFETY: the caller guarantees `compressor` is null or a live
    // compressor no other call is using.
    let compressor = match unsafe { compressor_mut(compressor) } {
        Ok(compressor) => compressor,
        Err(status) => return status,
    };
    compressor.progress =
        callback.map(|callback| HostProgress { callback, user_data });
    SsStatus::Ok
}

/// Reads every disc twice, to hash it and sort its sectors into audio,
/// data and exceptions, and then to cut its data into chunks and its audio
/// into blocks, keeping each unique one, as `options` says. Discs are
/// handled on up to `options.worker_count` threads at once.
///
/// It may be called again, for example with another window size; the
/// previous chunks are dropped first. An option it refuses leaves them in
/// place, but if chunking fails, the compressor has no chunks until it
/// succeeds. The sorting doesn't depend on the options, so the compressor
/// keeps it from the first call that finished it, until
/// `ssmd_compressor_compress`: later calls read each disc once, and report
/// no `SS_STAGE_CLASSIFYING` progress.
///
/// # Returns
///
/// * `SS_STATUS_OK`.
/// * `SS_STATUS_NULL_ARGUMENT` if `compressor` is null.
/// * `SS_STATUS_OUT_OF_ORDER` if the compressor has compressed.
/// * `SS_STATUS_UNSUPPORTED_HASH_TYPE` or `SS_STATUS_INVALID_ARGUMENT` for
///   an unknown `hash_type` or `storage`.
/// * `SS_STATUS_INVALID_WINDOW_SIZE`.
/// * `SS_STATUS_INVALID_CUE_SHEET` if a sheet doesn't fit its disc's files.
/// * `SS_STATUS_ARCHIVE_TOO_LARGE` if the discs hold more different Mode 2
///   subheaders or exception sectors than the format can number.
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
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_compressor_chunk(
    compressor: *mut SsmdCompressor,
    options: SsChunkOptions,
) -> SsStatus {
    // SAFETY: the caller guarantees `compressor` is null or a live
    // compressor no other call is using.
    let compressor = match unsafe { compressor_mut(compressor) } {
        Ok(compressor) => compressor,
        Err(status) => return status,
    };
    status(compressor.chunk(options))
}

/// Writes the total size in bytes of the unique data chunks and audio
/// blocks to `out_size`.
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
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_compressor_unique_size(
    compressor: *const SsmdCompressor,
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
/// each) or a dictionary size. The audio, its compressed blocks and their
/// index, is left out: it depends on neither size, so it doesn't change
/// which size is smallest.
///
/// It trains a dictionary on the sample `SS_DICTIONARY_FAST` takes, with
/// zstd's default trainer, whatever level the archive will be compressed
/// with, compresses every data chunk at `level`, capped at 7, keeping only
/// the sizes, and adds the rest of the prefix (disc manifests and chunk
/// index, which grow with the number of chunks). The sample is kept until
/// `ssmd_compressor_compress` and reused by calls whose dictionary sizes
/// give the same sample: every size up to 128 KiB takes the same 16 MiB.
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
/// * `SS_STATUS_VERIFICATION_FAILED` if, with `SS_STORAGE_SOURCE`, a disc
///   reads back different.
/// * `SS_STATUS_CANCELLED` or `SS_STATUS_CALLBACK_ERROR` if the read
///   callback returns that.
/// * `SS_STATUS_DICTIONARY_FAILED`, `SS_STATUS_COMPRESSION_FAILED` or
///   `SS_STATUS_INTERNAL_ERROR`.
///
/// # Safety
///
/// `compressor` must be a live compressor, not in use by another call,
/// including one whose callback is making this call. `out_size` must be
/// valid for writing one `uint64_t`.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_compressor_test_compression(
    compressor: *mut SsmdCompressor,
    level: i32,
    dictionary_size: u64,
    worker_count: usize,
    out_size: *mut u64,
) -> SsStatus {
    if out_size.is_null() {
        return SsStatus::NullArgument;
    }
    // SAFETY: the caller guarantees `compressor` is null or a live
    // compressor no other call is using.
    let compressor = match unsafe { compressor_mut(compressor) } {
        Ok(compressor) => compressor,
        Err(status) => return status,
    };
    let estimate =
        compressor.test_compression(level, dictionary_size, worker_count);
    status(estimate.map(|size| {
        // SAFETY: `out_size` is non-null (checked above), and the caller
        // guarantees it's valid for writing one `uint64_t`, which is `u64`.
        unsafe { out_size.write(size) };
    }))
}

/// Rebuilds every disc from the unique chunks and blocks and checks it
/// against the hash taken while it was read, which extraction checks too,
/// on up to `worker_count` threads (0 for one per core). Each disc also has
/// two threads fetching its chunks. Two different chunks with the same
/// hash would make a disc rebuild wrong; this stops that reaching the
/// archive. It's optional, but recommended.
///
/// # Returns
///
/// * `SS_STATUS_OK`.
/// * `SS_STATUS_NULL_ARGUMENT` if `compressor` is null.
/// * `SS_STATUS_OUT_OF_ORDER` if the compressor isn't chunked.
/// * `SS_STATUS_VERIFICATION_FAILED` if a disc doesn't rebuild, or, with
///   `SS_STORAGE_SOURCE`, a file reads back different.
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
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_compressor_verify(
    compressor: *mut SsmdCompressor,
    worker_count: usize,
) -> SsStatus {
    // SAFETY: the caller guarantees `compressor` is null or a live
    // compressor no other call is using.
    let compressor = match unsafe { compressor_mut(compressor) } {
        Ok(compressor) => compressor,
        Err(status) => return status,
    };
    status(compressor.verify(worker_count))
}

/// Compresses every unique audio block with FLAC, trains the dictionary
/// and compresses every unique data chunk, and passes the compressed audio
/// and data to `write` in order, on the calling thread. Each disc's chunks
/// are stored in the order the disc uses them. Then it builds the
/// archive's prefix, written to `out` with the dictionary's size. The
/// archive is the prefix followed by everything `write` was given.
///
/// This uses up the chunks. After it succeeds, only
/// `ssmd_compressor_free` may follow, which frees the prefix too. After it
/// fails, the compressor needs `ssmd_compressor_chunk` again before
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
///   `MAX_DICTIONARY_SIZE`, or `options.dictionary_training` isn't an
///   `SS_DICTIONARY_*` value.
/// * `SS_STATUS_VERIFICATION_FAILED` if, with `SS_STORAGE_SOURCE`, a file
///   reads back different.
/// * `SS_STATUS_CANCELLED` or `SS_STATUS_CALLBACK_ERROR` if `write`, the
///   read callback or the progress callback returns that.
/// * `SS_STATUS_ARCHIVE_TOO_LARGE` if the discs or their metadata are more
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
/// - `out` must be valid for writing one `SsCompressed`.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_compressor_compress(
    compressor: *mut SsmdCompressor,
    options: SsCompressOptions,
    write: SsArchiveWriteFn,
    write_user_data: *mut c_void,
    out: *mut SsCompressed,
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
        // guarantees it's valid for writing one `SsCompressed`.
        unsafe { out.write(compressed) };
    }))
}

/// Frees a compressor, and the prefix it gave. A null `compressor` is
/// ignored.
///
/// # Safety
///
/// A non-null `compressor` must come from `ssmd_compressor_new`, not have
/// been freed already, and not be used afterwards, nor while this runs. It
/// must not be in use by another call either, including one whose callback
/// is making this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ssmd_compressor_free(compressor: *mut SsmdCompressor) {
    if !compressor.is_null() {
        // SAFETY: `compressor` is non-null (checked above), and the caller
        // guarantees it's a pointer `ssmd_compressor_new` made with
        // `Box::into_raw`, not freed yet and not used again.
        drop(unsafe { Box::from_raw(compressor) });
    }
}
