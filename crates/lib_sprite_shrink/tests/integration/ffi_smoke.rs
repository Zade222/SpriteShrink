//! Calls the C exports directly from Rust, the way a C host would, and
//! checks them against the Rust API.

use std::{
    ffi::{CStr, CString, c_void},
    fmt::Display,
    hash::Hash,
    marker::PhantomData,
    mem::offset_of,
    ptr, slice,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
};

use bitcode::{Encode, encode};
use sprite_shrink_test_support::assert_bytes_eq;
use sprite_shrink::{
    HASH_TYPE_XXH3_64, HASH_TYPE_XXH3_128, MAX_DICTIONARY_SIZE, ChunkLocation,
    ChunkOptions, ChunkStorage, CompressOptions, CompressionResult,
    DictionaryTraining, FileHeader, FileManifestParent, Hashable, InputFile,
    SSAChunkMeta, SSMCFormatData, SSMCTocEntry, SpriteShrinkError,
    build_ssmc_prefix, chunk_files, chunk_layout_order,
    ffi::{
        SS_DICTIONARY_FAST, SS_DICTIONARY_FULL, SS_STORAGE_MEMORY,
        SS_STORAGE_SOURCE, SsCallbackStatus, SsChunkOptions, SsCompressOptions,
        SsCompressed, SsProgress, SsStage, SsStatus, SsmcArchive,
        SsmcCompressor, SsmcFileReader, SsmcInput, ssmc_archive_file_count,
        ssmc_archive_free, ssmc_archive_open_memory, ssmc_archive_open_reader,
        ssmc_compressor_chunk, ssmc_compressor_compress, ssmc_compressor_free,
        ssmc_compressor_new, ssmc_compressor_set_progress,
        ssmc_compressor_test_compression, ssmc_compressor_unique_size,
        ssmc_compressor_verify, ssmc_file_name, ssmc_file_reader_free,
        ssmc_file_reader_open, ssmc_file_reader_read, ssmc_file_size,
        ssmc_file_write,
    },
    parse_file_header, parse_ssmc_format_data,
};

const CHUNKS: [&[u8]; 3] = [b"AAAA", b"BBB", b"CCCCC"];

/// Each file's name and the `CHUNKS` it's made of. They're out of name
/// order so the tests see the table of contents get sorted, two share a
/// chunk, and one is empty.
const FILES: [(&str, &[usize]); 3] =
    [("b.bin", &[0, 1]), ("a.bin", &[0, 2]), ("c.bin", &[])];

/// The chunk metadata of a file made of `CHUNKS` `chunks`, with `hashes`
/// standing for their hashes.
fn chunk_metadata<H: Copy>(
    hashes: [H; 3],
    chunks: &[usize],
) -> Vec<SSAChunkMeta<H>> {
    let mut offset = 0;

    chunks
        .iter()
        .map(|&i| {
            let length = u32::try_from(CHUNKS[i].len()).unwrap();
            let meta = SSAChunkMeta { hash: hashes[i], offset, length };
            offset += u64::from(length);
            meta
        })
        .collect()
}

/// The table of contents and manifests of `FILES`, sorted by name as an
/// archive lists them.
fn files_metadata<H: Copy>(
    hashes: [H; 3],
) -> (Vec<SSMCTocEntry>, Vec<FileManifestParent<H>>) {
    let mut files = FILES;
    files.sort_by_key(|&(name, _)| name);
    files
        .iter()
        .map(|&(name, chunks)| {
            let chunk_metadata = chunk_metadata(hashes, chunks);
            let size = chunk_metadata
                .iter()
                .map(|chunk| u64::from(chunk.length))
                .sum();
            let entry = SSMCTocEntry {
                filename: name.to_owned(),
                uncompressed_size: size,
            };
            let manifest = FileManifestParent {
                chunk_count: chunk_metadata.len() as u64,
                chunk_metadata,
            };
            (entry, manifest)
        })
        .unzip()
}

/// Bytes the reading tests put after an archive's prefix, where its stored
/// chunks would be. They aren't zstd: nothing decodes them.
const DATA_AFTER_PREFIX: &[u8] = b"compressed chunks";

/// An archive for `FILES` built with `build_ssmc_prefix`: the prefix, with
/// a chunk index that decodes, then `DATA_AFTER_PREFIX`.
fn rust_archive<H>(hashes: [H; 3], hash_type: u8) -> Vec<u8>
where
    H: Copy + Eq + Hash + Encode,
{
    rust_archive_stored_as(hashes, hash_type, 10)
}

/// [`rust_archive`], with each chunk's stored length in the chunk index
/// `stored_len`.
fn rust_archive_stored_as<H>(
    hashes: [H; 3],
    hash_type: u8,
    stored_len: u32,
) -> Vec<u8>
where
    H: Copy + Eq + Hash + Encode,
{
    let (toc, manifests) = files_metadata(hashes);
    // Encoded as pairs, which decode as the map the parser reads, in the
    // order an archive lays its chunks out. The parsers never read the
    // data, so any contiguous locations will do.
    let layout = chunk_layout_order(&manifests, |manifest| {
        manifest.chunk_metadata.iter().map(|chunk| chunk.hash)
    });
    let chunk_index: Vec<(H, ChunkLocation)> = layout
        .iter()
        .zip(0_u64..)
        .map(|(&hash, i)| {
            (
                hash,
                ChunkLocation { offset: i * 10, compressed_length: stored_len },
            )
        })
        .collect();
    let enc_chunk_index = encode(&chunk_index);
    let dictionary = b"dictionary bytes".to_vec();
    let comp = CompressionResult {
        dictionary_size: dictionary.len() as u64,
        dictionary,
        enc_chunk_index_size: enc_chunk_index.len() as u64,
        enc_chunk_index,
    };

    let mut archive =
        build_ssmc_prefix(&toc, &manifests, &comp, hash_type).unwrap();
    archive.extend_from_slice(DATA_AFTER_PREFIX);
    archive
}

/// Where `archive`'s metadata ends and its stored chunks begin.
fn prefix_len(archive: &[u8]) -> usize {
    let header =
        parse_file_header(&archive[..FileHeader::HEADER_SIZE as usize])
            .unwrap();
    let start = header.format_data_offset as usize;
    let format_data = parse_ssmc_format_data(
        &archive[start..start + size_of::<SSMCFormatData>()],
    )
    .unwrap();
    usize::try_from(format_data.metadata_prefix_end()).unwrap()
}

/// Chunk sizes for compressing: 64 to 1024 bytes, averaging 256, so the
/// small test files still split into many chunks.
const WINDOW_SIZE: u64 = 256;
const DICTIONARY_SIZE: u64 = 1024;
const COMPRESSION_LEVEL: i32 = 3;
const WORKER_COUNT: usize = 2;

/// Text-like files to compress. `patched.bin` differs from `base.bin` in
/// ten bytes, so most of its chunks are shared.
fn round_trip_files() -> Vec<(String, Vec<u8>)> {
    let lines = |seed: u64, count: u64| -> Vec<u8> {
        (0..count)
            .flat_map(|i| {
                format!("entry {i:04}: value {}\n", (i * 7919 + seed) % 10007)
                    .into_bytes()
            })
            .collect()
    };
    let base = lines(0, 600);
    let mut patched = base.clone();
    patched[5000..5010].copy_from_slice(b"PATCHED!!!");

    vec![
        ("base.bin".to_string(), base),
        ("patched.bin".to_string(), patched),
        ("other.bin".to_string(), lines(3, 300)),
    ]
}

/// [`round_trip_files`] cut to a few kilobytes each, with the patch moved
/// into what's left, so Miri runs through them in reasonable time.
fn small_files() -> Vec<(String, Vec<u8>)> {
    round_trip_files()
        .into_iter()
        .map(|(name, mut data)| {
            data.truncate(3000);
            if name == "patched.bin" {
                data[1000..1010].copy_from_slice(b"PATCHED!!!");
            }
            (name, data)
        })
        .collect()
}

// Compressing through the compressor

/// The host side of an input read callback: the inputs, and the status to
/// return from read number `fail_at` (from 0) on.
struct Inputs {
    files: Vec<(CString, Vec<u8>)>,
    fail_at: Option<(usize, i32)>,
    reads: AtomicUsize,
}

impl Inputs {
    fn new(files: &[(String, Vec<u8>)]) -> Self {
        let files = files
            .iter()
            .map(|(name, data)| {
                (CString::new(name.as_str()).unwrap(), data.clone())
            })
            .collect();
        Self { files, fail_at: None, reads: AtomicUsize::new(0) }
    }

    /// The inputs as `ssmc_compressor_new` takes them, pointing into
    /// `self`.
    fn c_inputs(&self) -> Vec<SsmcInput> {
        self.files
            .iter()
            .map(|(name, data)| SsmcInput {
                name: name.as_ptr(),
                size: data.len() as u64,
            })
            .collect()
    }
}

unsafe extern "C" fn read_input(
    user_data: *mut c_void,
    input: usize,
    offset: u64,
    buffer: *mut u8,
    length: usize,
) -> i32 {
    // SAFETY: these tests pass an `Inputs` that outlives the compressor,
    // and only read it, from any thread.
    let host = unsafe { &*user_data.cast::<Inputs>() };
    let read = host.reads.fetch_add(1, Ordering::SeqCst);
    if let Some((at, status)) = host.fail_at
        && read >= at
    {
        return status;
    }
    let bytes = host.files.get(input).and_then(|(_, data)| {
        let start = usize::try_from(offset).ok()?;
        data.get(start..start.checked_add(length)?)
    });
    let Some(bytes) = bytes else {
        return SsCallbackStatus::Error as i32;
    };
    // SAFETY: the library passes a buffer of `length` writable bytes, and
    // `bytes` is `length` bytes of the host's own.
    unsafe { buffer.copy_from_nonoverlapping(bytes.as_ptr(), length) };
    SsCallbackStatus::Ok as i32
}

/// The host side of a progress callback: every report, and the status to
/// return from report number `stop_at` (from 0) on.
#[derive(Default)]
struct ProgressLog {
    reports: Mutex<Vec<SsProgress>>,
    stop_at: Option<(usize, i32)>,
}

impl ProgressLog {
    fn reports(&self) -> Vec<SsProgress> {
        self.reports.lock().unwrap().clone()
    }
}

unsafe extern "C" fn log_progress(
    user_data: *mut c_void,
    progress: *const SsProgress,
) -> i32 {
    // SAFETY: these tests pass a `ProgressLog` that outlives the
    // compressor; its lock makes it safe to use from any thread.
    let log = unsafe { &*user_data.cast::<ProgressLog>() };
    // SAFETY: the library passes a report that's valid for the call.
    let report = unsafe { *progress };
    // A panic can't unwind out of an `extern "C"` function, so a poisoned
    // lock is recovered rather than unwrapped.
    let mut reports =
        log.reports.lock().unwrap_or_else(PoisonError::into_inner);
    reports.push(report);
    match log.stop_at {
        Some((at, status)) if reports.len() > at => status,
        _ => SsCallbackStatus::Ok as i32,
    }
}

/// A compressor, freed when dropped. It borrows its inputs and progress
/// log, which its callbacks read.
struct Compressor<'a> {
    compressor: *mut SsmcCompressor,
    _host: PhantomData<&'a ()>,
}

impl Drop for Compressor<'_> {
    fn drop(&mut self) {
        // SAFETY: `compressor` came from `ssmc_compressor_new` and is freed
        // once, here.
        unsafe { ssmc_compressor_free(self.compressor) };
    }
}

fn chunk_options(hash_type: u8, storage: u8) -> SsChunkOptions {
    SsChunkOptions {
        hash_type,
        storage,
        window_size: WINDOW_SIZE,
        worker_count: WORKER_COUNT,
    }
}

fn compress_options() -> SsCompressOptions {
    SsCompressOptions {
        compression_level: COMPRESSION_LEVEL,
        dictionary_size: DICTIONARY_SIZE,
        dictionary_training: SS_DICTIONARY_FAST,
        worker_count: WORKER_COUNT,
    }
}

impl<'a> Compressor<'a> {
    fn new(inputs: &'a Inputs) -> Result<Self, SsStatus> {
        let c_inputs = inputs.c_inputs();
        let mut compressor = ptr::null_mut();
        // SAFETY: `c_inputs` points into `inputs`, alive for the call.
        // `read_input` is thread-safe with an `Inputs`, which outlives the
        // compressor, which borrows it. `compressor` is a local.
        let status = unsafe {
            ssmc_compressor_new(
                c_inputs.as_ptr(),
                c_inputs.len(),
                Some(read_input),
                ptr::from_ref(inputs).cast_mut().cast(),
                &raw mut compressor,
            )
        };
        match status {
            SsStatus::Ok => Ok(Self { compressor, _host: PhantomData }),
            status => Err(status),
        }
    }

    fn log_progress_to(&mut self, log: &'a ProgressLog) {
        // SAFETY: the compressor is live, and `log_progress` may be called
        // from any thread with a `ProgressLog`, which outlives the
        // compressor, which borrows it.
        let status = unsafe {
            ssmc_compressor_set_progress(
                self.compressor,
                Some(log_progress),
                ptr::from_ref(log).cast_mut().cast(),
            )
        };
        assert_eq!(status, SsStatus::Ok);
    }

    fn chunk(&mut self, options: SsChunkOptions) -> SsStatus {
        // SAFETY: the compressor is live and used by this thread only.
        unsafe { ssmc_compressor_chunk(self.compressor, options) }
    }

    fn unique_size(&self) -> Result<u64, SsStatus> {
        let mut size = 0;
        // SAFETY: the compressor is live and `size` is a local.
        match unsafe {
            ssmc_compressor_unique_size(self.compressor, &raw mut size)
        } {
            SsStatus::Ok => Ok(size),
            status => Err(status),
        }
    }

    fn test_compression(&mut self) -> Result<u64, SsStatus> {
        self.test_compression_with(DICTIONARY_SIZE)
    }

    fn test_compression_with(
        &mut self,
        dictionary_size: u64,
    ) -> Result<u64, SsStatus> {
        let mut size = 0;
        // SAFETY: the compressor is live, used by this thread only, and
        // `size` is a local.
        let status = unsafe {
            ssmc_compressor_test_compression(
                self.compressor,
                COMPRESSION_LEVEL,
                dictionary_size,
                WORKER_COUNT,
                &raw mut size,
            )
        };
        match status {
            SsStatus::Ok => Ok(size),
            status => Err(status),
        }
    }

    fn verify(&mut self) -> SsStatus {
        // SAFETY: the compressor is live and used by this thread only.
        unsafe { ssmc_compressor_verify(self.compressor, WORKER_COUNT) }
    }

    /// The archive: the prefix, then everything the write callback got.
    fn compress(&mut self) -> Result<Vec<u8>, SsStatus> {
        let mut sink = Sink::new(SsCallbackStatus::Ok as i32);
        let mut archive = self.compress_to(compress_options(), &mut sink)?;
        archive.extend_from_slice(&sink.data);
        Ok(archive)
    }

    /// Compresses with `options`, writing to `sink`, and returns the
    /// prefix.
    fn compress_to(
        &mut self,
        options: SsCompressOptions,
        sink: &mut Sink,
    ) -> Result<Vec<u8>, SsStatus> {
        let mut out = SsCompressed {
            prefix: ptr::null(),
            prefix_len: 0,
            dictionary_size: 0,
        };
        // SAFETY: the compressor is live and used by this thread only,
        // `collect` is called on this thread with `sink`, borrowed for the
        // call, and `out` is a local.
        let status = unsafe {
            ssmc_compressor_compress(
                self.compressor,
                options,
                Some(collect),
                ptr::from_mut(sink).cast(),
                &raw mut out,
            )
        };
        if status != SsStatus::Ok {
            return Err(status);
        }
        // SAFETY: the compressor owns `prefix_len` bytes at `prefix` until
        // it's freed, which `self` keeps from happening during this borrow.
        Ok(unsafe { slice::from_raw_parts(out.prefix, out.prefix_len) }
            .to_vec())
    }
}

/// `files` compressed through the compressor, chunked first with a larger
/// window and then again with `WINDOW_SIZE`, as a host tuning the window
/// does, and verified.
fn c_archive(
    files: &[(String, Vec<u8>)],
    hash_type: u8,
    storage: u8,
) -> Vec<u8> {
    let inputs = Inputs::new(files);
    let mut compressor = Compressor::new(&inputs).unwrap();
    let trial = SsChunkOptions {
        window_size: 4 * WINDOW_SIZE,
        ..chunk_options(hash_type, storage)
    };
    assert_eq!(compressor.chunk(trial), SsStatus::Ok);
    assert!(compressor.test_compression().unwrap() > 0);
    assert_eq!(
        compressor.chunk(chunk_options(hash_type, storage)),
        SsStatus::Ok
    );
    assert_eq!(compressor.verify(), SsStatus::Ok);
    compressor.compress().unwrap()
}

/// `files` compressed with the Rust API, in memory, with the settings
/// `c_archive` uses.
fn rust_compressed_archive<H>(
    files: &[(String, Vec<u8>)],
    hash_type: u8,
) -> Vec<u8>
where
    H: Hashable + Ord + Display + Encode,
{
    let data: Arc<Vec<Vec<u8>>> =
        Arc::new(files.iter().map(|(_, data)| data.clone()).collect());
    let inputs = files
        .iter()
        .map(|(name, data)| InputFile {
            name: name.clone(),
            size: data.len() as u64,
        })
        .collect();
    let read = move |input: usize, offset: u64, buf: &mut [u8]| {
        let start = usize::try_from(offset).unwrap();
        buf.copy_from_slice(&data[input][start..start + buf.len()]);
        Ok::<_, SpriteShrinkError>(())
    };
    let options = ChunkOptions {
        window_size: WINDOW_SIZE,
        worker_threads: WORKER_COUNT,
        storage: ChunkStorage::Memory,
    };
    let chunked =
        chunk_files::<H, _, _, _, _>(inputs, read, || false, options, |_| {})
            .unwrap();

    let mut stored = Vec::new();
    let options = CompressOptions {
        compression_level: COMPRESSION_LEVEL,
        dictionary_size: DICTIONARY_SIZE,
        dictionary_training: DictionaryTraining::Fast,
        worker_threads: WORKER_COUNT,
        hash_type,
    };
    let write = |bytes: &[u8]| {
        stored.extend_from_slice(bytes);
        Ok::<_, SpriteShrinkError>(())
    };
    let compressed = chunked.compress(options, write, |_| {}).unwrap();
    let mut archive = compressed.prefix;
    archive.extend_from_slice(&stored);
    archive
}

const STORAGES: [u8; 2] = [SS_STORAGE_MEMORY, SS_STORAGE_SOURCE];

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn the_compressor_builds_the_archive_the_rust_api_builds() {
    let files = round_trip_files();
    let expected = [
        (
            HASH_TYPE_XXH3_64,
            rust_compressed_archive::<u64>(&files, HASH_TYPE_XXH3_64),
        ),
        (
            HASH_TYPE_XXH3_128,
            rust_compressed_archive::<u128>(&files, HASH_TYPE_XXH3_128),
        ),
    ];
    for (hash_type, rust) in expected {
        for storage in STORAGES {
            assert_bytes_eq(
                &c_archive(&files, hash_type, storage),
                &rust,
                &format!("hash type {hash_type}, storage {storage}"),
            );
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn a_compressor_that_has_compressed_only_frees() {
    let inputs = Inputs::new(&small_files());
    let mut compressor = Compressor::new(&inputs).unwrap();
    assert_eq!(
        compressor.chunk(chunk_options(HASH_TYPE_XXH3_64, SS_STORAGE_MEMORY)),
        SsStatus::Ok
    );
    compressor.compress().unwrap();

    let chunk = chunk_options(HASH_TYPE_XXH3_64, SS_STORAGE_MEMORY);
    assert_eq!(compressor.chunk(chunk), SsStatus::OutOfOrder);
    assert_eq!(compressor.compress(), Err(SsStatus::OutOfOrder));
    assert_eq!(compressor.verify(), SsStatus::OutOfOrder);
}

/// The reports of one stage, checked to start at 0 of `total` and to
/// count up to it.
fn assert_stage_counts_up(reports: &[SsProgress], stage: SsStage, total: u64) {
    let stage_reports: Vec<_> =
        reports.iter().filter(|report| report.stage == stage).collect();
    assert_eq!(
        stage_reports.first().map(|report| (report.done, report.total)),
        Some((0, total)),
        "{stage:?}"
    );
    assert!(
        stage_reports.windows(2).all(|pair| pair[0].done <= pair[1].done),
        "{stage:?}"
    );
    assert_eq!(
        stage_reports.last().map(|report| report.done),
        Some(total),
        "{stage:?}"
    );
}

#[test]
fn files_are_chunked_and_verified_through_the_compressor() {
    let files = small_files();
    let total: u64 = files.iter().map(|(_, data)| data.len() as u64).sum();
    for hash_type in [HASH_TYPE_XXH3_64, HASH_TYPE_XXH3_128] {
        for storage in STORAGES {
            let case = format!("hash type {hash_type}, storage {storage}");
            let inputs = Inputs::new(&files);
            let log = ProgressLog::default();
            let mut compressor = Compressor::new(&inputs).unwrap();
            compressor.log_progress_to(&log);

            assert_eq!(
                compressor.chunk(chunk_options(hash_type, storage)),
                SsStatus::Ok,
                "{case}"
            );
            let unique = compressor.unique_size().unwrap();
            // patched.bin repeats most of base.bin.
            assert!(
                unique > 0 && unique < total,
                "{case}: {unique} of {total}"
            );
            assert_eq!(compressor.verify(), SsStatus::Ok, "{case}");

            let reports = log.reports();
            assert_stage_counts_up(&reports, SsStage::Chunking, total);
            assert_stage_counts_up(&reports, SsStage::Verifying, total);
            assert!(
                reports.iter().all(|report| {
                    matches!(
                        report.stage,
                        SsStage::Chunking | SsStage::Verifying
                    )
                }),
                "{case}"
            );
        }
    }
}

#[test]
fn a_failing_or_cancelling_callback_stops_the_compressor_with_its_status() {
    let files = small_files();
    let chunk = chunk_options(HASH_TYPE_XXH3_64, SS_STORAGE_SOURCE);
    for (respond, expected) in [
        (SsCallbackStatus::Cancelled as i32, SsStatus::Cancelled),
        (7, SsStatus::CallbackError),
    ] {
        // The read callback, while chunking: the compressor is left
        // without chunks.
        let inputs =
            Inputs { fail_at: Some((0, respond)), ..Inputs::new(&files) };
        let mut compressor = Compressor::new(&inputs).unwrap();
        assert_eq!(
            compressor.chunk(chunk),
            expected,
            "chunking, read {respond}"
        );
        assert_eq!(compressor.verify(), SsStatus::OutOfOrder, "read {respond}");

        // The read callback, while verifying from source: the chunks stay.
        let inputs = Inputs::new(&files);
        let mut compressor = Compressor::new(&inputs).unwrap();
        assert_eq!(compressor.chunk(chunk), SsStatus::Ok);
        let inputs_read = inputs.reads.load(Ordering::SeqCst);
        drop(compressor);
        let inputs = Inputs {
            fail_at: Some((inputs_read, respond)),
            ..Inputs::new(&files)
        };
        let mut compressor = Compressor::new(&inputs).unwrap();
        assert_eq!(compressor.chunk(chunk), SsStatus::Ok);
        assert_eq!(compressor.verify(), expected, "verifying, read {respond}");
        assert!(compressor.unique_size().is_ok(), "read {respond}");

        // The progress callback, in memory, where nothing after chunking
        // reads: stopping at its first report, and at its second, once a
        // file is chunked.
        let inputs = Inputs::new(&files);
        let at_start = ProgressLog {
            stop_at: Some((0, respond)),
            ..ProgressLog::default()
        };
        let at_end = ProgressLog {
            stop_at: Some((1, respond)),
            ..ProgressLog::default()
        };
        let mut compressor = Compressor::new(&inputs).unwrap();
        let memory = chunk_options(HASH_TYPE_XXH3_64, SS_STORAGE_MEMORY);
        for log in [&at_start, &at_end] {
            compressor.log_progress_to(log);
            assert_eq!(
                compressor.chunk(memory),
                expected,
                "progress {respond}"
            );
            assert_eq!(
                compressor.verify(),
                SsStatus::OutOfOrder,
                "progress {respond}"
            );
        }
    }
}

/// The compressor checks for a stop only when it fetches more chunks, up
/// to a thousand at a time, so the writes check too: the chunk whose report
/// asked to stop is the last one written, and no report follows.
#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn a_progress_callback_stops_compressing_at_the_next_chunk() {
    let inputs = Inputs::new(&round_trip_files());
    /*Reports 0 to 3: training the dictionary, then 0, 1 and 2 chunks
    compressed. The compressor fetches the first chunk alone, to learn its
    size, and the rest together after it's written, so a stop after the
    second chunk is past the last fetch.*/
    let cancelled = SsCallbackStatus::Cancelled as i32;
    let log =
        ProgressLog { stop_at: Some((3, cancelled)), ..ProgressLog::default() };
    let mut compressor = Compressor::new(&inputs).unwrap();
    let chunk = chunk_options(HASH_TYPE_XXH3_64, SS_STORAGE_MEMORY);
    assert_eq!(compressor.chunk(chunk), SsStatus::Ok);
    compressor.log_progress_to(&log);

    let mut sink = Sink::new(SsCallbackStatus::Ok as i32);
    assert_eq!(
        compressor.compress_to(compress_options(), &mut sink),
        Err(SsStatus::Cancelled)
    );
    assert_eq!(sink.writes, 2);
    let reports = log.reports();
    assert_eq!(reports.len(), 4, "{reports:?}");
    let last = reports[3];
    assert_eq!((last.stage, last.done), (SsStage::Compressing, 2));
    assert!(last.total > 3, "{last:?}");
}

/// `ssmc_compressor_new` with null pointers and bad names.
fn assert_bad_input_is_refused(inputs: &Inputs) {
    let c_inputs = inputs.c_inputs();
    let user_data: *mut c_void = ptr::from_ref(inputs).cast_mut().cast();
    let mut out = ptr::null_mut();
    let new = |inputs: *const SsmcInput,
               count,
               out: *mut *mut SsmcCompressor| {
        // SAFETY: each case passes `count` inputs at `inputs` or null, and
        // a local or null for `out`; none of them succeeds.
        unsafe {
            ssmc_compressor_new(inputs, count, Some(read_input), user_data, out)
        }
    };
    assert_eq!(new(ptr::null(), 1, &raw mut out), SsStatus::NullArgument);
    assert_eq!(
        new(c_inputs.as_ptr(), c_inputs.len(), ptr::null_mut()),
        SsStatus::NullArgument
    );
    // SAFETY: a null read callback is refused before anything is read.
    let status = unsafe {
        ssmc_compressor_new(
            c_inputs.as_ptr(),
            c_inputs.len(),
            None,
            user_data,
            &raw mut out,
        )
    };
    assert_eq!(status, SsStatus::NullArgument);

    let not_utf8 = c"caf\xe9.bin";
    let names = [
        (ptr::null(), SsStatus::NullArgument),
        (not_utf8.as_ptr(), SsStatus::InvalidName),
        (c"dir/a.bin".as_ptr(), SsStatus::InvalidName),
        (c_inputs[0].name, SsStatus::InvalidName),
    ];
    for (name, expected) in names {
        let mut with_name = c_inputs.clone();
        with_name.push(SsmcInput { name, size: 0 });
        assert_eq!(
            new(with_name.as_ptr(), with_name.len(), &raw mut out),
            expected,
            "{name:?}"
        );
    }
    assert!(out.is_null());
}

/// The calls on a new `compressor` before it has chunks, then with bad
/// options. Leaves it with chunks.
fn assert_bad_calls_are_refused(compressor: &mut Compressor<'_>) {
    assert_eq!(compressor.unique_size(), Err(SsStatus::OutOfOrder));
    assert_eq!(compressor.test_compression(), Err(SsStatus::OutOfOrder));
    assert_eq!(compressor.verify(), SsStatus::OutOfOrder);
    assert_eq!(compressor.compress(), Err(SsStatus::OutOfOrder));

    // A refused option leaves the chunks already made.
    let chunk = chunk_options(HASH_TYPE_XXH3_64, SS_STORAGE_MEMORY);
    assert_eq!(compressor.chunk(chunk), SsStatus::Ok);
    let bad_options = [
        (SsChunkOptions { storage: 2, ..chunk }, SsStatus::InvalidArgument),
        (
            SsChunkOptions { hash_type: 0, ..chunk },
            SsStatus::UnsupportedHashType,
        ),
        (
            SsChunkOptions { window_size: 1, ..chunk },
            SsStatus::InvalidWindowSize,
        ),
    ];
    for (options, expected) in bad_options {
        assert_eq!(compressor.chunk(options), expected, "{options:?}");
        assert!(compressor.unique_size().is_ok(), "{options:?}");
    }
    // So do a dictionary size over the limit and an unknown training
    // level, which compressing checks before using the chunks up.
    let too_large = MAX_DICTIONARY_SIZE + 1;
    assert_eq!(
        compressor.test_compression_with(too_large),
        Err(SsStatus::InvalidArgument)
    );
    let bad_compress = [
        SsCompressOptions { dictionary_size: too_large, ..compress_options() },
        SsCompressOptions {
            dictionary_training: SS_DICTIONARY_FULL + 1,
            ..compress_options()
        },
    ];
    for options in bad_compress {
        let mut sink = Sink::new(SsCallbackStatus::Ok as i32);
        assert_eq!(
            compressor.compress_to(options, &mut sink),
            Err(SsStatus::InvalidArgument),
            "{options:?}"
        );
        assert!(compressor.unique_size().is_ok(), "{options:?}");
    }
}

/// Every call with each of its pointers null in turn. `compressor` has
/// chunks, so a null pointer is the only reason to refuse.
fn assert_null_pointers_are_refused(compressor: &mut Compressor<'_>) {
    let chunk = chunk_options(HASH_TYPE_XXH3_64, SS_STORAGE_MEMORY);
    let null = ptr::null_mut();
    let mut size = 0_u64;
    let mut estimate = 0_u64;
    let mut compressed =
        SsCompressed { prefix: ptr::null(), prefix_len: 0, dictionary_size: 0 };
    let handle = compressor.compressor;
    let options = compress_options();
    // Each call passes one null where a pointer is needed, which the
    // library must refuse before using anything else.
    let statuses = [
        // SAFETY: a null compressor.
        unsafe { ssmc_compressor_set_progress(null, None, ptr::null_mut()) },
        // SAFETY: a null compressor.
        unsafe { ssmc_compressor_chunk(null, chunk) },
        // SAFETY: a null compressor; `size` is a local.
        unsafe { ssmc_compressor_unique_size(null, &raw mut size) },
        // SAFETY: a null `out_size`; the compressor is live.
        unsafe { ssmc_compressor_unique_size(handle, ptr::null_mut()) },
        // SAFETY: a null compressor; `estimate` is a local.
        unsafe {
            ssmc_compressor_test_compression(
                null,
                3,
                1024,
                1,
                &raw mut estimate,
            )
        },
        // SAFETY: a null `out_size`; the compressor is live and used by
        // this thread only.
        unsafe {
            ssmc_compressor_test_compression(
                handle,
                3,
                1024,
                1,
                ptr::null_mut(),
            )
        },
        // SAFETY: a null compressor.
        unsafe { ssmc_compressor_verify(null, 1) },
        // SAFETY: a null compressor, refused before `collect` is called;
        // `compressed` is a local.
        unsafe {
            ssmc_compressor_compress(
                null,
                options,
                Some(collect),
                ptr::null_mut(),
                &raw mut compressed,
            )
        },
        // SAFETY: a null `write`; the compressor is live and used by this
        // thread only.
        unsafe {
            ssmc_compressor_compress(
                handle,
                options,
                None,
                ptr::null_mut(),
                &raw mut compressed,
            )
        },
        // SAFETY: a null `out`, refused before `collect` is called; the
        // compressor is live and used by this thread only.
        unsafe {
            ssmc_compressor_compress(
                handle,
                options,
                Some(collect),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        },
    ];
    for (index, status) in statuses.into_iter().enumerate() {
        assert_eq!(status, SsStatus::NullArgument, "call {index}");
    }
}

/// One test, so that under Miri the files are built and chunked once:
/// nextest runs each test in its own process.
#[test]
fn the_compressor_refuses_null_pointers_bad_options_and_calls_out_of_order() {
    let inputs = Inputs::new(&small_files());
    assert_bad_input_is_refused(&inputs);
    let mut compressor = Compressor::new(&inputs).unwrap();
    assert_bad_calls_are_refused(&mut compressor);
    assert_null_pointers_are_refused(&mut compressor);
}

/// A host may pass on whatever a failed call left behind, which is null, so
/// every exported free function must accept null.
#[test]
fn every_free_accepts_null() {
    // SAFETY: `ssmc_compressor_free` ignores a null pointer.
    unsafe { ssmc_compressor_free(ptr::null_mut()) };
    // SAFETY: `ssmc_archive_free` ignores a null pointer.
    unsafe { ssmc_archive_free(ptr::null_mut()) };
    // SAFETY: `ssmc_file_reader_free` ignores a null pointer.
    unsafe { ssmc_file_reader_free(ptr::null_mut()) };
}

/// Opens `archive` through the C exports and writes every file out, the
/// way a C host would, in table of contents order. Returns the first status
/// other than `SS_STATUS_OK`.
fn ffi_extract(archive: &[u8]) -> Result<Vec<(String, Vec<u8>)>, SsStatus> {
    let opened = Opened::memory(archive)?;
    (0..opened.file_count())
        .map(|file| Ok((opened.name(file)?, opened.write(file)?)))
        .collect()
}

fn assert_round_trip_extracts_original_files(hash_type: u8) {
    let mut files = round_trip_files();
    let archive = c_archive(&files, hash_type, SS_STORAGE_MEMORY);

    // The table of contents is sorted by name.
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let extracted = ffi_extract(&archive).unwrap();
    let names = |set: &[(String, Vec<u8>)]| -> Vec<String> {
        set.iter().map(|(name, _)| name.clone()).collect()
    };
    assert_eq!(names(&extracted), names(&files));
    for ((name, data), (_, original)) in extracted.iter().zip(&files) {
        assert_bytes_eq(data, original, name);
    }

    let host = ArchiveBytes::new(archive);
    for how in [Open::Memory, Open::Reader] {
        let opened = Opened::open(how, &host).unwrap();
        for (file, (name, original)) in files.iter().enumerate() {
            assert_bytes_eq(
                &opened.write(file).unwrap(),
                original,
                &format!("{how:?}: {name}"),
            );

            // Read through a reader in pieces of an odd length, last piece
            // first, so most reads start inside a chunk another read
            // decoded.
            let mut reader = opened.reader(file).unwrap();
            let mut read = vec![0; original.len()];
            let pieces: Vec<usize> =
                (0..original.len()).step_by(1000).collect();
            for &start in pieces.iter().rev() {
                let end = (start + 1000).min(original.len());
                read[start..end].copy_from_slice(
                    &reader.read(start as u64, end - start).unwrap(),
                );
            }
            assert_bytes_eq(
                &read,
                original,
                &format!("{how:?}: {name}, in pieces"),
            );
            // Then whole, so the chunks at the end, which the reader has
            // dropped from its cache by now, are decoded again.
            let whole = reader.read(0, original.len()).unwrap();
            assert_bytes_eq(
                &whole,
                original,
                &format!("{how:?}: {name}, whole"),
            );
        }
    }
}

/// Flips one bit at a time across the compressed chunks of an archive and
/// extracts it each time.
fn assert_damaged_chunks_are_never_extracted(hash_type: u8) {
    let mut files = round_trip_files();
    let archive = c_archive(&files, hash_type, SS_STORAGE_MEMORY);
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut damaged_count = 0;
    // Every 7th byte, cycling through the bits, keeps the run short.
    for (step, index) in
        (prefix_len(&archive)..archive.len()).step_by(7).enumerate()
    {
        let mut damaged = archive.clone();
        damaged[index] ^= 1 << (step % 8);
        match ffi_extract(&damaged) {
            // A flip zstd decodes to the same bytes is harmless.
            Ok(extracted) => assert_eq!(extracted, files, "byte {index}"),
            Err(status) => {
                assert_eq!(status, SsStatus::DamagedData, "byte {index}");
                damaged_count += 1;
            }
        }
    }
    assert!(damaged_count > 0, "no flip was caught");
}

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn damaged_chunks_are_never_extracted() {
    assert_damaged_chunks_are_never_extracted(HASH_TYPE_XXH3_64);
    assert_damaged_chunks_are_never_extracted(HASH_TYPE_XXH3_128);
}

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn a_compressed_archive_extracts_its_original_files() {
    assert_round_trip_extracts_original_files(HASH_TYPE_XXH3_64);
    assert_round_trip_extracts_original_files(HASH_TYPE_XXH3_128);
}

// Reading an archive through the handle

/// Where an archive is opened from.
#[derive(Clone, Copy, Debug)]
enum Open {
    Memory,
    Reader,
}

/// The host side of a read callback: the archive's bytes, and the status
/// to return from read number `fail_at` (from 0) on.
struct ArchiveBytes {
    bytes: Vec<u8>,
    fail_at: Option<(usize, i32)>,
    reads: AtomicUsize,
    /// The most bytes one read has asked for.
    largest_read: AtomicUsize,
}

impl ArchiveBytes {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            fail_at: None,
            reads: AtomicUsize::new(0),
            largest_read: AtomicUsize::new(0),
        }
    }
}

unsafe extern "C" fn read_archive(
    user_data: *mut c_void,
    offset: u64,
    buffer: *mut u8,
    length: usize,
) -> i32 {
    // SAFETY: these tests pass an `ArchiveBytes` that outlives the archive.
    let host = unsafe { &*user_data.cast::<ArchiveBytes>() };
    let read = host.reads.fetch_add(1, Ordering::SeqCst);
    host.largest_read.fetch_max(length, Ordering::SeqCst);
    if let Some((at, status)) = host.fail_at
        && read >= at
    {
        return status;
    }
    let bytes = usize::try_from(offset)
        .ok()
        .and_then(|start| host.bytes.get(start..start.checked_add(length)?));
    let Some(bytes) = bytes else {
        return SsCallbackStatus::Error as i32;
    };
    // SAFETY: the library passes a buffer of `length` writable bytes, and
    // `bytes` is `length` bytes of the host's own.
    unsafe { buffer.copy_from_nonoverlapping(bytes.as_ptr(), length) };
    SsCallbackStatus::Ok as i32
}

/// An open archive, freed when dropped. It borrows what it was opened
/// from.
struct Opened<'a> {
    archive: *mut SsmcArchive,
    _source: PhantomData<&'a ()>,
}

impl Drop for Opened<'_> {
    fn drop(&mut self) {
        // SAFETY: `archive` came from an open function, is freed once, here,
        // and every reader of it borrowed `self`, so has been freed.
        unsafe { ssmc_archive_free(self.archive) };
    }
}

impl<'a> Opened<'a> {
    fn memory(bytes: &'a [u8]) -> Result<Self, SsStatus> {
        let mut archive = ptr::null_mut();
        // SAFETY: `bytes` stays valid and unchanged while the handle, which
        // borrows it, lives. `archive` is a local.
        let status = unsafe {
            ssmc_archive_open_memory(
                bytes.as_ptr(),
                bytes.len(),
                &raw mut archive,
            )
        };
        Self::from(status, archive)
    }

    fn from_reader(host: &'a ArchiveBytes) -> Result<Self, SsStatus> {
        let mut archive = ptr::null_mut();
        // SAFETY: `read_archive` is thread-safe with an `ArchiveBytes`,
        // which outlives the handle, which borrows it. `archive` is a local.
        let status = unsafe {
            ssmc_archive_open_reader(
                Some(read_archive),
                ptr::from_ref(host).cast_mut().cast(),
                host.bytes.len() as u64,
                &raw mut archive,
            )
        };
        Self::from(status, archive)
    }

    fn open(how: Open, host: &'a ArchiveBytes) -> Result<Self, SsStatus> {
        match how {
            Open::Memory => Self::memory(&host.bytes),
            Open::Reader => Self::from_reader(host),
        }
    }

    fn from(
        status: SsStatus,
        archive: *mut SsmcArchive,
    ) -> Result<Self, SsStatus> {
        match status {
            SsStatus::Ok => Ok(Self { archive, _source: PhantomData }),
            status => Err(status),
        }
    }

    fn file_count(&self) -> usize {
        let mut count = 0;
        // SAFETY: the archive is open and `count` is a local.
        let status =
            unsafe { ssmc_archive_file_count(self.archive, &raw mut count) };
        assert_eq!(status, SsStatus::Ok);
        count
    }

    fn name(&self, file: usize) -> Result<String, SsStatus> {
        let mut name = ptr::null();
        // SAFETY: the archive is open and `name` is a local.
        match unsafe { ssmc_file_name(self.archive, file, &raw mut name) } {
            // SAFETY: the library wrote a nul-terminated string the archive
            // owns, and the archive is still open.
            SsStatus::Ok => unsafe { CStr::from_ptr(name) }
                .to_str()
                .map(str::to_owned)
                .map_err(|_not_utf8| SsStatus::InvalidName),
            status => Err(status),
        }
    }

    fn size(&self, file: usize) -> Result<u64, SsStatus> {
        let mut size = 0;
        // SAFETY: the archive is open and `size` is a local.
        match unsafe { ssmc_file_size(self.archive, file, &raw mut size) } {
            SsStatus::Ok => Ok(size),
            status => Err(status),
        }
    }

    /// File `file`'s bytes, through `ssmc_file_write`, with the write
    /// callback answering `respond` to each call.
    fn write_responding(
        &self,
        file: usize,
        respond: i32,
    ) -> Result<Vec<u8>, SsStatus> {
        let mut sink = Sink::new(respond);
        // SAFETY: the archive is open, and `collect` is called on this
        // thread with the local `sink`, which outlives the call.
        let status = unsafe {
            ssmc_file_write(
                self.archive,
                file,
                Some(collect),
                (&raw mut sink).cast(),
                WORKER_COUNT,
            )
        };
        match status {
            SsStatus::Ok => Ok(sink.data),
            status => Err(status),
        }
    }

    fn write(&self, file: usize) -> Result<Vec<u8>, SsStatus> {
        self.write_responding(file, SsCallbackStatus::Ok as i32)
    }

    fn reader(&self, file: usize) -> Result<FileReader<'_>, SsStatus> {
        let mut reader = ptr::null_mut();
        // SAFETY: the archive is open and outlives the reader, which
        // borrows `self`. `reader` is a local.
        match unsafe {
            ssmc_file_reader_open(self.archive, file, &raw mut reader)
        } {
            SsStatus::Ok => Ok(FileReader { reader, _archive: PhantomData }),
            status => Err(status),
        }
    }
}

/// What a write callback collects, how many calls it got, and what it
/// answers.
struct Sink {
    data: Vec<u8>,
    writes: usize,
    respond: i32,
}

impl Sink {
    fn new(respond: i32) -> Self {
        Self { data: Vec::new(), writes: 0, respond }
    }
}

unsafe extern "C" fn collect(
    user_data: *mut c_void,
    data: *const u8,
    length: usize,
) -> i32 {
    // SAFETY: these tests pass a `Sink`, used by nothing else during the
    // call.
    let sink = unsafe { &mut *user_data.cast::<Sink>() };
    assert!(!data.is_null());
    // SAFETY: the library passes `length` readable bytes.
    sink.data.extend_from_slice(unsafe { slice::from_raw_parts(data, length) });
    sink.writes += 1;
    sink.respond
}

/// A reader of one file, freed when dropped.
struct FileReader<'a> {
    reader: *mut SsmcFileReader,
    _archive: PhantomData<&'a Opened<'a>>,
}

impl Drop for FileReader<'_> {
    fn drop(&mut self) {
        // SAFETY: `reader` came from `ssmc_file_reader_open`, is freed once,
        // here, and its archive is still open: the reader borrows it.
        unsafe { ssmc_file_reader_free(self.reader) };
    }
}

impl FileReader<'_> {
    /// `length` bytes from `offset`, read into an uninitialized buffer, as
    /// one from C's `malloc` is.
    fn read(
        &mut self,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, SsStatus> {
        let mut buffer = Vec::with_capacity(length);
        // SAFETY: the reader is open and used by this thread only, and
        // `buffer` has room for `length` bytes, which nothing else uses.
        let status = unsafe {
            ssmc_file_reader_read(
                self.reader,
                offset,
                length,
                buffer.as_mut_ptr(),
            )
        };
        match status {
            SsStatus::Ok => {
                // SAFETY: the read succeeded, so it wrote all `length` bytes
                // of the buffer's capacity.
                unsafe { buffer.set_len(length) };
                Ok(buffer)
            }
            status => Err(status),
        }
    }
}

/// `FILES` archived with the Rust API in both hash widths. The chunk index
/// points at bytes that aren't zstd, so nothing here decodes a chunk and
/// Miri can run it.
fn listed_archives() -> [Vec<u8>; 2] {
    [
        rust_archive([1_u64, 2, 3], HASH_TYPE_XXH3_64),
        rust_archive([1_u128, 2, 3], HASH_TYPE_XXH3_128),
    ]
}

#[test]
fn an_archive_opened_either_way_lists_its_files() {
    for bytes in listed_archives() {
        let host = ArchiveBytes::new(bytes);
        for how in [Open::Memory, Open::Reader] {
            let opened = Opened::open(how, &host)
                .unwrap_or_else(|status| panic!("{how:?}: {status:?}"));
            assert_eq!(opened.file_count(), 3, "{how:?}");
            let files: Vec<(String, u64)> = (0..3)
                .map(|file| {
                    (opened.name(file).unwrap(), opened.size(file).unwrap())
                })
                .collect();
            assert_eq!(
                files,
                [
                    ("a.bin".to_owned(), 9),
                    ("b.bin".to_owned(), 7),
                    ("c.bin".to_owned(), 0)
                ],
                "{how:?}"
            );
            assert_eq!(opened.name(3), Err(SsStatus::FileOutOfRange));
            assert_eq!(opened.size(3), Err(SsStatus::FileOutOfRange));
            assert!(matches!(opened.reader(3), Err(SsStatus::FileOutOfRange)));
            assert_eq!(opened.write(3), Err(SsStatus::FileOutOfRange));

            // Refused before the buffer is used or anything is read.
            let mut reader = opened.reader(1).unwrap();
            assert_eq!(reader.read(5, 3), Err(SsStatus::ReadOutOfRange));
            assert_eq!(reader.read(u64::MAX, 2), Err(SsStatus::ReadOutOfRange));
            assert_eq!(reader.read(7, 0), Ok(Vec::new()));
            assert_eq!(opened.reader(2).unwrap().read(0, 0), Ok(Vec::new()));
            // An empty file gets no write calls, so this callback's error
            // never comes back.
            let fail = SsCallbackStatus::Error as i32;
            assert_eq!(
                opened.write_responding(2, fail),
                Ok(Vec::new()),
                "{how:?}"
            );
        }
    }
}

#[test]
fn a_damaged_or_cut_short_archive_is_refused_on_opening() {
    let [bytes, _] = listed_archives();
    let prefix_end = prefix_len(&bytes);

    let cut = ArchiveBytes::new(bytes[..prefix_end - 1].to_vec());
    for how in [Open::Memory, Open::Reader] {
        let expected = match how {
            // Parsing finds a section past the end of the bytes.
            Open::Memory => SsStatus::InvalidArchive,
            // Refused before the prefix is read.
            Open::Reader => SsStatus::ArchiveTooLarge,
        };
        assert!(
            matches!(Opened::open(how, &cut), Err(status) if status == expected),
            "{how:?}"
        );
    }

    let mut not_ssmc = bytes.clone();
    not_ssmc[..8].copy_from_slice(b"NOTSSMC!");
    let mut no_such_hash = rust_archive([1_u64, 2, 3], HASH_TYPE_XXH3_64);
    no_such_hash[offset_of!(FileHeader, hash_type)] = 0xEE;
    // A reader would allocate a chunk's stored length before reading it.
    let stored_too_long =
        rust_archive_stored_as([1_u64, 2, 3], HASH_TYPE_XXH3_64, u32::MAX);
    for (bytes, expected) in [
        (not_ssmc, SsStatus::InvalidArchive),
        (no_such_hash, SsStatus::UnsupportedHashType),
        (stored_too_long, SsStatus::InvalidArchive),
    ] {
        let host = ArchiveBytes::new(bytes);
        for how in [Open::Memory, Open::Reader] {
            assert!(
                matches!(Opened::open(how, &host), Err(status) if status == expected),
                "{how:?}: expected {expected:?}"
            );
        }
    }
}

#[test]
fn stored_data_past_the_end_of_the_archive_is_damaged_data() {
    for bytes in listed_archives() {
        // The metadata, without the stored chunks it points to.
        let host = ArchiveBytes::new(bytes[..prefix_len(&bytes)].to_vec());
        for how in [Open::Memory, Open::Reader] {
            let opened = Opened::open(how, &host).unwrap();
            assert_eq!(
                opened.reader(0).unwrap().read(0, 1),
                Err(SsStatus::DamagedData),
                "{how:?}"
            );
            // A write loads the dictionary into zstd, which is C, before it
            // reads anything.
            if !cfg!(miri) {
                assert_eq!(
                    opened.write(0),
                    Err(SsStatus::DamagedData),
                    "{how:?}"
                );
            }
        }
    }
}

#[test]
fn opening_through_a_reader_reads_only_the_metadata() {
    let [mut bytes, _] = listed_archives();
    let metadata_end = prefix_len(&bytes);
    // A data offset far past the metadata, as damage could leave it.
    let header =
        parse_file_header(&bytes[..FileHeader::HEADER_SIZE as usize]).unwrap();
    let at = header.format_data_offset as usize
        + offset_of!(SSMCFormatData, data_offset);
    bytes.resize(metadata_end + 64 * 1024, 0);
    let far = bytes.len() as u64;
    bytes[at..at + 8].copy_from_slice(&far.to_le_bytes());

    let host = ArchiveBytes::new(bytes);
    Opened::from_reader(&host).unwrap();
    assert!(host.largest_read.load(Ordering::SeqCst) <= metadata_end);
}

#[test]
fn a_failing_or_cancelling_read_callback_stops_a_read_with_its_status() {
    let [bytes, _] = listed_archives();
    for (respond, expected) in [
        (SsCallbackStatus::Cancelled as i32, SsStatus::Cancelled),
        (SsCallbackStatus::Error as i32, SsStatus::CallbackError),
        (7, SsStatus::CallbackError),
    ] {
        let opening = {
            let host = ArchiveBytes::new(bytes.clone());
            drop(Opened::from_reader(&host).unwrap());
            host.reads.load(Ordering::SeqCst)
        };
        // The first read after opening fails, before any chunk is decoded.
        let host = ArchiveBytes {
            fail_at: Some((opening, respond)),
            ..ArchiveBytes::new(bytes.clone())
        };
        let opened = Opened::from_reader(&host).unwrap();
        assert_eq!(
            opened.reader(0).unwrap().read(0, 1),
            Err(expected),
            "{respond}"
        );
    }
}

#[test]
fn a_null_archive_reader_out_pointer_or_buffer_is_refused() {
    let [bytes, _] = listed_archives();
    let opened = Opened::memory(&bytes).unwrap();
    let mut out_archive = ptr::null_mut();
    let mut count = 0;
    let mut name = ptr::null();
    let mut size = 0;
    let mut out_reader = ptr::null_mut();
    let mut byte = [0_u8; 1];

    let reader = opened.reader(0).unwrap();
    // Each call passes one null where a pointer is needed, which the
    // library must refuse before using anything else.
    let statuses = [
        // SAFETY: a null `data`; `out_archive` is a local.
        unsafe {
            ssmc_archive_open_memory(ptr::null(), 0, &raw mut out_archive)
        },
        // SAFETY: a null `out_archive`; `bytes` is live.
        unsafe {
            ssmc_archive_open_memory(
                bytes.as_ptr(),
                bytes.len(),
                ptr::null_mut(),
            )
        },
        // SAFETY: a null `read`; `out_archive` is a local.
        unsafe {
            ssmc_archive_open_reader(
                None,
                ptr::null_mut(),
                0,
                &raw mut out_archive,
            )
        },
        // SAFETY: a null `out_archive`, refused before `read` is called.
        unsafe {
            ssmc_archive_open_reader(
                Some(read_archive),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
            )
        },
        // SAFETY: a null archive; `count` is a local.
        unsafe { ssmc_archive_file_count(ptr::null(), &raw mut count) },
        // SAFETY: a null `out_count`; the archive is open.
        unsafe { ssmc_archive_file_count(opened.archive, ptr::null_mut()) },
        // SAFETY: a null archive; `name` is a local.
        unsafe { ssmc_file_name(ptr::null(), 0, &raw mut name) },
        // SAFETY: a null `out_name`; the archive is open.
        unsafe { ssmc_file_name(opened.archive, 0, ptr::null_mut()) },
        // SAFETY: a null archive; `size` is a local.
        unsafe { ssmc_file_size(ptr::null(), 0, &raw mut size) },
        // SAFETY: a null `out_size`; the archive is open.
        unsafe { ssmc_file_size(opened.archive, 0, ptr::null_mut()) },
        // SAFETY: a null archive, refused before `collect` is called.
        unsafe {
            ssmc_file_write(ptr::null(), 0, Some(collect), ptr::null_mut(), 1)
        },
        // SAFETY: a null `write`; the archive is open.
        unsafe { ssmc_file_write(opened.archive, 0, None, ptr::null_mut(), 1) },
        // SAFETY: a null archive; `out_reader` is a local.
        unsafe { ssmc_file_reader_open(ptr::null(), 0, &raw mut out_reader) },
        // SAFETY: a null `out_reader`; the archive is open.
        unsafe { ssmc_file_reader_open(opened.archive, 0, ptr::null_mut()) },
        // SAFETY: a null reader; `byte` is a local.
        unsafe {
            ssmc_file_reader_read(ptr::null_mut(), 0, 1, byte.as_mut_ptr())
        },
        // SAFETY: a null buffer; the reader is open and used by this thread only.
        unsafe { ssmc_file_reader_read(reader.reader, 0, 1, ptr::null_mut()) },
    ];
    for (index, status) in statuses.into_iter().enumerate() {
        assert_eq!(status, SsStatus::NullArgument, "call {index}");
    }
    assert!(out_archive.is_null() && out_reader.is_null());

    drop(reader);
    // SAFETY: `ssmc_archive_free` ignores a null pointer.
    unsafe { ssmc_archive_free(ptr::null_mut()) };
    // SAFETY: `ssmc_file_reader_free` ignores a null pointer.
    unsafe { ssmc_file_reader_free(ptr::null_mut()) };
}

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn a_failing_or_cancelling_callback_stops_a_write_with_its_status() {
    let files = round_trip_files();
    let archive = c_archive(&files, HASH_TYPE_XXH3_64, SS_STORAGE_MEMORY);
    let opening = {
        let host = ArchiveBytes::new(archive.clone());
        drop(Opened::from_reader(&host).unwrap());
        host.reads.load(Ordering::SeqCst)
    };
    for (respond, expected) in [
        (SsCallbackStatus::Cancelled as i32, SsStatus::Cancelled),
        (7, SsStatus::CallbackError),
    ] {
        let opened = Opened::memory(&archive).unwrap();
        assert_eq!(
            opened.write_responding(0, respond),
            Err(expected),
            "write {respond}"
        );

        let host = ArchiveBytes {
            fail_at: Some((opening, respond)),
            ..ArchiveBytes::new(archive.clone())
        };
        let opened = Opened::from_reader(&host).unwrap();
        assert_eq!(opened.write(0), Err(expected), "read {respond}");
    }
}
