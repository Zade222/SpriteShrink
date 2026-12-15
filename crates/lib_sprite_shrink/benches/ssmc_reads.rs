//! Reading an SSMC archive through the C interface, as a host does: opening
//! it, writing files out whole, and reading parts of a file through a file
//! reader.
//!
//! The archive is generated, laid out like one game's archive: a 4 MiB ROM,
//! five revisions and regional variants of it with small differences, and
//! four unrelated 32 KiB files. It's chunked at the CLI's default 2 KiB
//! window. The files compress to about an eighth of their size, where real
//! ROMs compress to about half, so decoding costs less than usual here and
//! the costs around it show more.
//!
//! - `open`: opening the archive and freeing it, from memory and through a
//!   read callback.
//! - `write`: every file written out with `ssmc_file_write`, one per core,
//!   and the 32 KiB files on their own.
//! - `read`: the 4 MiB ROM read through a file reader in order, 4 KiB and
//!   512 bytes at a time (the 512-byte reads cover its first 1 MiB), from
//!   memory and through a read callback, and 256 reads of 4 KiB at fixed
//!   random offsets.
//!
//! Before the timings, the bench prints how much heap an open archive
//! holds, and a reader once it has read the whole ROM, counted by the
//! global allocator.
//!
//! ```text
//! cargo bench -p sprite_shrink --bench ssmc_reads -- --save-baseline before
//! cargo bench -p sprite_shrink --bench ssmc_reads -- --baseline before
//! ```

use std::{
    alloc::{GlobalAlloc, Layout, System},
    ffi::c_void,
    hint::black_box,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use criterion::{
    BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
};
use sprite_shrink::{
    HASH_TYPE_XXH3_64, ChunkOptions, ChunkStorage, CompressOptions,
    DictionaryTraining, InputFile, SpriteShrinkError, chunk_files,
    ffi::{
        SsCallbackStatus, SsStatus, SsmcArchive, SsmcFileReader,
        ssmc_archive_free, ssmc_archive_open_memory, ssmc_archive_open_reader,
        ssmc_file_reader_free, ssmc_file_reader_open, ssmc_file_reader_read,
        ssmc_file_write,
    },
};
use sprite_shrink_test_support::{XorShift, tiled_bytes};

const WINDOW_SIZE: u64 = 2 * 1024;
const ROM_LEN: usize = 4 * 1024 * 1024;
const SMALL_LEN: usize = 32 * 1024;
const VARIANTS: u64 = 5;
const SMALL_FILES: u64 = 4;
/// The 512-byte reads cover this much of the ROM, to keep a sample short.
const SMALL_READS_SPAN: usize = 1024 * 1024;
const RANDOM_READS: usize = 256;

/// The system allocator, counting the bytes allocated and not yet freed.
///
/// Not tested under Miri, as other `unsafe` code is: Miri can't run this
/// benchmark, whose chunks are decoded by zstd, which is C. Each method
/// only forwards to `System` and adds to a counter, and the benchmark isn't
/// part of the library.
struct Counting;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every method forwards to `System` with the caller's arguments
// unchanged, so `System` upholds the `GlobalAlloc` contract; the counter
// only adds and subtracts the sizes the caller passed.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `alloc`'s contract for `layout`, which
        // is passed on unchanged.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller guarantees `ptr` came from this allocator,
        // which got it from `System`, with this `layout`.
        unsafe { System.dealloc(ptr, layout) };
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(
        &self,
        ptr: *mut u8,
        layout: Layout,
        new_size: usize,
    ) -> *mut u8 {
        // SAFETY: the caller guarantees `ptr` came from this allocator,
        // which got it from `System`, with `layout`, and that `new_size` is
        // valid for `layout`'s alignment.
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
            LIVE_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The game's files: the ROM, its variants and the small files.
fn game_files() -> Vec<(String, Vec<u8>)> {
    let rom = tiled_bytes(0x5EED_1001, ROM_LEN);
    let mut files = vec![("game.bin".to_owned(), rom.clone())];
    for variant in 1..=VARIANTS {
        let mut bytes = rom.clone();
        let mut rng = XorShift::new(0x5EED_2000 + variant);
        for patch in 0..8 {
            let at = usize::try_from(rng.next_u64() % (ROM_LEN as u64 - 4096))
                .expect("within the ROM");
            let len = 256 << (patch % 4);
            bytes.splice(
                at..at + len,
                tiled_bytes(0x5EED_3000 + variant * 16 + patch, len),
            );
        }
        files.push((format!("game (variant {variant}).bin"), bytes));
    }
    for small in 0..SMALL_FILES {
        files.push((
            format!("extra {small}.bin"),
            tiled_bytes(0x5EED_4000 + small, SMALL_LEN),
        ));
    }
    // In the order the archive lists them.
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

/// The whole archive for `files`, built with the Rust API as the CLI
/// builds one.
fn build_archive(files: &[(String, Vec<u8>)]) -> Vec<u8> {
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
        let start = usize::try_from(offset).expect("offsets fit in memory");
        let bytes = data
            .get(input)
            .and_then(|file| file.get(start..start + buf.len()))
            .ok_or_else(|| {
                SpriteShrinkError::External(
                    format!(
                        "no {} bytes at {offset} in input {input}",
                        buf.len()
                    )
                    .into(),
                )
            })?;
        buf.copy_from_slice(bytes);
        Ok::<_, SpriteShrinkError>(())
    };
    let options = ChunkOptions {
        window_size: WINDOW_SIZE,
        worker_threads: 0,
        storage: ChunkStorage::Memory,
    };
    let chunked =
        chunk_files::<u64, _, _, _, _>(inputs, read, || false, options, |_| {})
            .expect("the files chunk");

    let mut stored = Vec::new();
    let options = CompressOptions {
        compression_level: 19,
        dictionary_size: 16 * 1024,
        dictionary_training: DictionaryTraining::Fast,
        worker_threads: 0,
        hash_type: HASH_TYPE_XXH3_64,
    };
    let write = |bytes: &[u8]| {
        stored.extend_from_slice(bytes);
        Ok::<_, SpriteShrinkError>(())
    };
    let compressed =
        chunked.compress(options, write, |_| {}).expect("the archive builds");
    let mut archive = compressed.prefix;
    archive.extend_from_slice(&stored);
    archive
}

/// A read callback over the archive's bytes, passed as `user_data`.
unsafe extern "C" fn read_bytes(
    user_data: *mut c_void,
    offset: u64,
    buffer: *mut u8,
    length: usize,
) -> i32 {
    // SAFETY: the bench passes a `Vec<u8>` that outlives the archive.
    let bytes = unsafe { &*user_data.cast::<Vec<u8>>() };
    let Some(bytes) = usize::try_from(offset)
        .ok()
        .and_then(|start| bytes.get(start..start.checked_add(length)?))
    else {
        return SsCallbackStatus::Error as i32;
    };
    // SAFETY: the library passes a buffer of `length` writable bytes, and
    // `bytes` is `length` bytes of the bench's own.
    unsafe { buffer.copy_from_nonoverlapping(bytes.as_ptr(), length) };
    SsCallbackStatus::Ok as i32
}

/// A write callback that counts the bytes it's given, passed a `usize` as
/// `user_data`.
unsafe extern "C" fn count_bytes(
    user_data: *mut c_void,
    data: *const u8,
    length: usize,
) -> i32 {
    // SAFETY: the bench passes a `usize` that outlives the call.
    let count = unsafe { &mut *user_data.cast::<usize>() };
    *count += length;
    black_box(data);
    SsCallbackStatus::Ok as i32
}

#[derive(Clone, Copy, Debug)]
enum Open {
    Memory,
    Reader,
}

/// Opens `bytes`, which must outlive the handle.
fn open(how: Open, bytes: &Vec<u8>) -> *mut SsmcArchive {
    let mut archive = ptr::null_mut();
    let status = match how {
        // SAFETY: `bytes` is `bytes.len()` readable bytes, unchanged until
        // the handle is freed.
        Open::Memory => unsafe {
            ssmc_archive_open_memory(
                bytes.as_ptr(),
                bytes.len(),
                &raw mut archive,
            )
        },
        // SAFETY: `read_bytes` reads the `Vec<u8>` passed as `user_data`,
        // which outlives the handle.
        Open::Reader => unsafe {
            ssmc_archive_open_reader(
                Some(read_bytes),
                ptr::from_ref(bytes).cast_mut().cast(),
                bytes.len() as u64,
                &raw mut archive,
            )
        },
    };
    assert_eq!(status, SsStatus::Ok);
    archive
}

fn free(archive: *mut SsmcArchive) {
    // SAFETY: `archive` came from `open` and its readers have been freed.
    unsafe { ssmc_archive_free(archive) };
}

fn write_file(archive: *mut SsmcArchive, file: usize) -> usize {
    let mut count = 0_usize;
    // SAFETY: `archive` is live, and `count_bytes` gets a `usize` that
    // outlives the call.
    let status = unsafe {
        ssmc_file_write(
            archive,
            file,
            Some(count_bytes),
            (&raw mut count).cast(),
            0,
        )
    };
    assert_eq!(status, SsStatus::Ok);
    count
}

fn open_reader(archive: *mut SsmcArchive, file: usize) -> *mut SsmcFileReader {
    let mut reader = ptr::null_mut();
    // SAFETY: `archive` is live and freed after the reader.
    let status =
        unsafe { ssmc_file_reader_open(archive, file, &raw mut reader) };
    assert_eq!(status, SsStatus::Ok);
    reader
}

fn read(reader: *mut SsmcFileReader, offset: usize, buffer: &mut [u8]) {
    // SAFETY: `reader` is live, and `buffer` is `buffer.len()` writable
    // bytes.
    let status = unsafe {
        ssmc_file_reader_read(
            reader,
            offset as u64,
            buffer.len(),
            buffer.as_mut_ptr(),
        )
    };
    assert_eq!(status, SsStatus::Ok);
}

fn free_reader(reader: *mut SsmcFileReader) {
    // SAFETY: `reader` came from `open_reader` and is freed once.
    unsafe { ssmc_file_reader_free(reader) };
}

/// Reads `span` bytes of file `file` in order, `buffer.len()` at a time.
fn read_in_order(
    archive: *mut SsmcArchive,
    file: usize,
    span: usize,
    buffer: &mut [u8],
) {
    let reader = open_reader(archive, file);
    for offset in (0..span).step_by(buffer.len()) {
        read(reader, offset, buffer);
    }
    free_reader(reader);
}

/// Checks that the reads give back what was stored; their speed counts for
/// nothing otherwise.
fn check_reads(
    files: &[(String, Vec<u8>)],
    archive_bytes: &Vec<u8>,
    rom_file: usize,
) {
    let archive = open(Open::Reader, archive_bytes);
    let reader = open_reader(archive, rom_file);
    let mut whole = vec![0; ROM_LEN];
    read(reader, 0, &mut whole);
    let stored = files.get(rom_file).map(|(_, rom)| rom);
    assert!(stored == Some(&whole), "the ROM doesn't read back");
    free_reader(reader);
    for (file, (_, data)) in files.iter().enumerate() {
        assert_eq!(write_file(archive, file), data.len());
    }
    free(archive);
}

/// Prints how much heap an open archive holds, and a reader once it has
/// read the whole ROM.
fn print_heap_held(
    file_count: usize,
    archive_bytes: &Vec<u8>,
    rom_file: usize,
) {
    let before = LIVE_BYTES.load(Ordering::Relaxed);
    let archive = open(Open::Memory, archive_bytes);
    let archive_held =
        LIVE_BYTES.load(Ordering::Relaxed).saturating_sub(before);
    let reader = open_reader(archive, rom_file);
    let mut buffer = vec![0; 4096];
    let before = LIVE_BYTES.load(Ordering::Relaxed);
    for offset in (0..ROM_LEN).step_by(buffer.len()) {
        read(reader, offset, &mut buffer);
    }
    let reader_held = LIVE_BYTES.load(Ordering::Relaxed).saturating_sub(before);
    free_reader(reader);
    free(archive);
    eprintln!(
        "archive: {} bytes, {file_count} files; an open archive holds {archive_held} \
         bytes, a reader that has read the ROM {reader_held} more",
        archive_bytes.len(),
    );
}

fn bench_open(c: &mut Criterion, archive_bytes: &Vec<u8>) {
    let mut group = c.benchmark_group("open");
    for how in [Open::Memory, Open::Reader] {
        group.bench_function(format!("{how:?}"), |b| {
            b.iter(|| free(open(how, black_box(archive_bytes))));
        });
    }
    group.finish();
}

fn bench_write(
    c: &mut Criterion,
    files: &[(String, Vec<u8>)],
    archive_bytes: &Vec<u8>,
) {
    let mut group = c.benchmark_group("write");
    group.sample_size(20);
    let archive = open(Open::Memory, archive_bytes);
    let total: usize = files.iter().map(|(_, data)| data.len()).sum();
    group.throughput(Throughput::Bytes(total as u64));
    group.bench_function("all_files", |b| {
        b.iter(|| {
            (0..files.len())
                .map(|file| write_file(archive, file))
                .sum::<usize>()
        });
    });
    let small: Vec<usize> = files
        .iter()
        .enumerate()
        .filter(|(_, (name, _))| name.starts_with("extra"))
        .map(|(file, _)| file)
        .collect();
    group.throughput(Throughput::Bytes(SMALL_FILES * SMALL_LEN as u64));
    group.bench_function("small_files", |b| {
        b.iter(|| {
            small.iter().map(|&file| write_file(archive, file)).sum::<usize>()
        });
    });
    group.finish();
    free(archive);
}

fn bench_read(c: &mut Criterion, archive_bytes: &Vec<u8>, rom_file: usize) {
    let mut group = c.benchmark_group("read");
    group.sample_size(20);
    for how in [Open::Memory, Open::Reader] {
        let archive = open(how, archive_bytes);
        for (name, span, read_len) in [
            ("sequential_4k", ROM_LEN, 4096),
            ("sequential_512", SMALL_READS_SPAN, 512),
        ] {
            group.throughput(Throughput::Bytes(span as u64));
            let mut buffer = vec![0; read_len];
            let id = BenchmarkId::new(name, format!("{how:?}"));
            group.bench_function(id, |b| {
                b.iter(|| read_in_order(archive, rom_file, span, &mut buffer));
            });
        }
        free(archive);
    }

    let archive = open(Open::Memory, archive_bytes);
    let mut rng = XorShift::new(0x5EED_5000);
    let offsets: Vec<usize> = (0..RANDOM_READS)
        .map(|_| {
            usize::try_from(rng.next_u64() % (ROM_LEN as u64 - 4096))
                .expect("within the ROM")
        })
        .collect();
    let mut buffer = vec![0; 4096];
    group.throughput(Throughput::Bytes((RANDOM_READS * buffer.len()) as u64));
    group.bench_function("random_4k", |b| {
        b.iter(|| {
            let reader = open_reader(archive, rom_file);
            for &offset in &offsets {
                read(reader, offset, &mut buffer);
            }
            free_reader(reader);
        });
    });
    group.finish();
    free(archive);
}

fn bench_ssmc_reads(c: &mut Criterion) {
    let files = game_files();
    let archive_bytes = build_archive(&files);
    let rom_file = files
        .iter()
        .position(|(name, _)| name == "game.bin")
        .expect("the ROM is one of the files");

    check_reads(&files, &archive_bytes, rom_file);
    print_heap_held(files.len(), &archive_bytes, rom_file);
    bench_open(c, &archive_bytes);
    bench_write(c, &files, &archive_bytes);
    bench_read(c, &archive_bytes, rom_file);
}

criterion_group!(benches, bench_ssmc_reads);
criterion_main!(benches);
