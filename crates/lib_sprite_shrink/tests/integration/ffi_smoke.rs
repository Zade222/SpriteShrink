//! Calls the C exports directly from Rust, the way a C host would, and
//! checks them against the Rust API.
//!
//! The callbacks for `verify_single_file_*` and `test_compression_*` hand
//! the library buffers from Rust's allocator, as their contract requires:
//! the library takes them back with `Vec::from_raw_parts`. The archive
//! builder instead copies the chunks and hands them back through
//! `free_chunks_cb`, so its callbacks lend the host's own buffers.

use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_void},
    fmt::{Debug, Display},
    hash::Hash,
    marker::PhantomData,
    mem::{
        ManuallyDrop, MaybeUninit,
        offset_of
    },
    ptr, slice,
    sync::{Arc, Mutex, atomic::{AtomicU64, AtomicUsize, Ordering}},
};

use bitcode::{Encode, encode};
use dashmap::DashMap;
use sha2::{Digest, Sha512};
use sprite_shrink_test_support::assert_bytes_eq;
use sprite_shrink::{
    HASH_TYPE_XXH3_64, HASH_TYPE_XXH3_128, MAX_WINDOW_SIZE, MIN_WINDOW_SIZE,
    ArchiveBuilder, ChunkLocation, CompressionResult,
    FileData, FileHeader, FileManifestParent, Hashable,
    SSAChunkMeta, SSMCFormatData, SSMCTocEntry, SerializedData, SpriteShrinkError,
    build_ssmc_prefix, create_file_manifest_and_chunks, parse_file_header,
    parse_format_data, process_file_in_memory,
    serialize_uncompressed_data, test_compression,
    ffi::{
        ArchiveBuilderArgsU64, ArchiveBuilderArgsU128, ArchiveBuilderU64,
        ArchiveBuilderU128, CreateFileManifestAndChunksArgs,
        FFIChunkDataArray, FFICompData, FFIFileData, FFIFileManifestChunks,
        FFIFileManifestParent, FFIProgress, FFIProgressType, FFISSAChunkMeta,
        FFISerializedOutput, FFITocEntry, FFIVecBytes,
        SerializeUncompressedDataArgsU64, SerializeUncompressedDataArgsU128,
        SsCallbackStatus, SsStatus, SsmcArchive, SsmcFileReader,
        TestCompressionArgsU64, TestCompressionArgsU128, U128Bytes,
        VerifySingleFileArgsU64, VerifySingleFileArgsU128,
        archive_builder_build_u64, archive_builder_build_u128,
        archive_builder_free_u64,
        archive_builder_free_u128, archive_builder_new_u64,
        archive_builder_new_u128, archive_builder_set_c_progress_u64,
        archive_builder_set_c_progress_u128,
        archive_builder_set_compression_level_u64,
        archive_builder_set_compression_level_u128,
        archive_builder_set_dictionary_size_u64,
        archive_builder_set_dictionary_size_u128,
        archive_builder_set_optimize_dictionary_u64,
        archive_builder_set_optimize_dictionary_u128,
        archive_builder_set_worker_count_u64,
        archive_builder_set_worker_count_u128, archive_data_free,
        build_ssmc_prefix_u64, build_ssmc_prefix_u128,
        create_file_manifest_and_chunks_u64,
        create_file_manifest_and_chunks_u128,
        free_file_manifest_and_chunks_u64,
        free_file_manifest_and_chunks_u128,
        free_processed_file_data_ffi,
        free_serialized_output_u64, free_serialized_output_u128,
        free_ssmc_prefix,
        process_file_in_memory_ffi,
        serialize_uncompressed_data_u64, serialize_uncompressed_data_u128,
        ssmc_archive_file_count, ssmc_archive_free, ssmc_archive_open_memory,
        ssmc_archive_open_reader, ssmc_file_name, ssmc_file_reader_free,
        ssmc_file_reader_open, ssmc_file_reader_read, ssmc_file_size,
        ssmc_file_write,
        test_compression_u64, test_compression_u128, verify_single_file_u64,
        verify_single_file_u128,
    },
};

const CHUNKS: [&[u8]; 3] = [b"AAAA", b"BBB", b"CCCCC"];

/// Hashes for `CHUNKS`, including the largest of each width.
const HASHES_U64: [u64; 3] = [1, u64::MAX, 7];
const HASHES_U128: [u128; 3] = [1, u128::MAX, 7];

/// Each file's name and the `CHUNKS` it's made of. They're out of name
/// order so the tests see the table of contents get sorted, two share a
/// chunk, and one is empty.
const FILES: [(&str, &[usize]); 3] = [
    ("b.bin", &[0, 1]),
    ("a.bin", &[0, 2]),
    ("c.bin", &[]),
];

/// The chunks a test host holds, keyed by hash. The callbacks get it
/// through `user_data`.
type ChunkStore<H> = HashMap<H, Vec<u8>>;

fn chunk_metadata<H: Copy>(hashes: [H; 3], chunks: &[usize])
    -> Vec<SSAChunkMeta<H>>
{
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

/// What `serialize_uncompressed_data` returns for `FILES`.
fn rust_serialize<H>(hashes: [H; 3]) -> SerializedData<H>
where
    H: Copy + Ord + Hash + Display + Send + Sync + 'static,
{
    let file_manifest = DashMap::new();
    for (name, chunks) in FILES {
        let chunk_metadata = chunk_metadata(hashes, chunks);
        file_manifest.insert(name.to_string(), FileManifestParent {
            chunk_count: chunk_metadata.len() as u64,
            chunk_metadata,
        });
    }

    serialize_uncompressed_data(&file_manifest)
}

/// The names and manifests a C host passes in for `FILES`. The pointers in
/// `name_ptrs` and `manifests` point into the other fields' heap buffers,
/// which don't move when this struct does.
struct HostInput<F> {
    _names: Vec<CString>,
    name_ptrs: Vec<*const c_char>,
    _chunk_metadata: Vec<Vec<FFISSAChunkMeta<F>>>,
    manifests: Vec<FFIFileManifestParent<F>>,
}

fn host_input<H: Copy, F: From<H>>(hashes: [H; 3]) -> HostInput<F> {
    let names: Vec<CString> = FILES
        .iter()
        .map(|(name, _)| CString::new(*name).unwrap())
        .collect();

    let chunk_metadata: Vec<Vec<FFISSAChunkMeta<F>>> = FILES
        .iter()
        .map(|(_, chunks)| {
            chunk_metadata(hashes, chunks)
                .into_iter()
                .map(|meta| FFISSAChunkMeta {
                    hash: meta.hash.into(),
                    offset: meta.offset,
                    length: meta.length,
                })
                .collect()
        })
        .collect();

    HostInput {
        name_ptrs: names.iter().map(|name| name.as_ptr()).collect(),
        _names: names,
        manifests: chunk_metadata
            .iter()
            .map(|meta| FFIFileManifestParent {
                chunk_metadata: meta.as_ptr(),
                chunk_metadata_len: meta.len(),
                chunk_metadata_cap: meta.capacity(),
            })
            .collect(),
        _chunk_metadata: chunk_metadata,
    }
}

/// Splits a `Vec` into the parts a callback hands the library.
fn into_raw_parts<T>(vec: Vec<T>) -> (*mut T, usize, usize) {
    let mut vec = ManuallyDrop::new(vec);
    (vec.as_mut_ptr(), vec.len(), vec.capacity())
}

/// Runs `serialize_uncompressed_data_u64` on `input`, after `edit` has
/// changed the arguments.
fn ffi_serialize_u64(
    input: &HostInput<u64>,
    edit: impl FnOnce(&mut SerializeUncompressedDataArgsU64),
) -> (SsStatus, *mut FFISerializedOutput<u64>) {
    let mut args = SerializeUncompressedDataArgsU64 {
        manifest_array_ptr: input.manifests.as_ptr(),
        filenames: input.name_ptrs.as_ptr(),
        manifest_len: input.manifests.len(),
    };
    edit(&mut args);
    let mut out = ptr::null_mut();

    // SAFETY: `args` points into `input`, which outlives the call.
    let status = unsafe {
        serialize_uncompressed_data_u64(&raw const args, &raw mut out)
    };
    (status, out)
}

/// Runs `serialize_uncompressed_data_u128` on `input`, after `edit` has
/// changed the arguments.
fn ffi_serialize_u128(
    input: &HostInput<U128Bytes>,
    edit: impl FnOnce(&mut SerializeUncompressedDataArgsU128),
) -> (SsStatus, *mut FFISerializedOutput<U128Bytes>) {
    let mut args = SerializeUncompressedDataArgsU128 {
        manifest_array_ptr: input.manifests.as_ptr(),
        filenames: input.name_ptrs.as_ptr(),
        manifest_len: input.manifests.len(),
    };
    edit(&mut args);
    let mut out = ptr::null_mut();

    // SAFETY: `args` points into `input`, which outlives the call.
    let status = unsafe {
        serialize_uncompressed_data_u128(&raw const args, &raw mut out)
    };
    (status, out)
}

/// Copies a table of contents the library wrote back into Rust types.
///
/// # Safety
///
/// `ptr` must point to `len` entries the library wrote, not yet freed.
unsafe fn read_toc(ptr: *const FFITocEntry, len: usize) -> Vec<SSMCTocEntry> {
    // SAFETY: the caller guarantees `ptr` holds `len` entries.
    let toc = unsafe { slice::from_raw_parts(ptr, len) };

    toc.iter()
        .map(|entry| SSMCTocEntry {
            // SAFETY: the library writes null-terminated filenames.
            filename: unsafe { CStr::from_ptr(entry.filename) }
                .to_str()
                .unwrap()
                .to_string(),
            uncompressed_size: entry.uncompressed_size,
        })
        .collect()
}

/// Copies manifests the library wrote back into Rust types, converting
/// each hash with `Into<H>`.
///
/// # Safety
///
/// `ptr` must point to `len` manifests the library wrote, not yet freed.
unsafe fn read_manifests<F, H>(
    ptr: *const FFIFileManifestParent<F>,
    len: usize,
) -> Vec<FileManifestParent<H>>
where
    F: Copy + Into<H>,
{
    // SAFETY: the caller guarantees `ptr` holds `len` manifests.
    let manifests = unsafe { slice::from_raw_parts(ptr, len) };

    manifests
        .iter()
        .map(|fmp| {
            // SAFETY: each manifest holds `chunk_metadata_len` entries.
            let metadata = unsafe {
                slice::from_raw_parts(
                    fmp.chunk_metadata,
                    fmp.chunk_metadata_len,
                )
            };
            FileManifestParent {
                chunk_count: metadata.len() as u64,
                chunk_metadata: metadata
                    .iter()
                    .map(|meta| SSAChunkMeta {
                        hash: meta.hash.into(),
                        offset: meta.offset,
                        length: meta.length,
                    })
                    .collect(),
            }
        })
        .collect()
}

/// Copies what `out` points to back into Rust types, converting each hash
/// with `Into<H>`.
///
/// # Safety
///
/// `out` must come from a successful `serialize_uncompressed_data_*` call
/// and not have been freed.
unsafe fn read_output<F, H>(out: *const FFISerializedOutput<F>)
    -> SerializedData<H>
where
    F: Copy + Into<H>,
    H: Eq + Hash,
{
    // SAFETY: the caller guarantees `out` is valid.
    let out = unsafe { &*out };
    // SAFETY: the library wrote `sorted_hashes_len` hashes at
    // `sorted_hashes_ptr`, and `out` hasn't been freed.
    let sorted_hashes = unsafe {
        slice::from_raw_parts(out.sorted_hashes_ptr, out.sorted_hashes_len)
    };

    SerializedData {
        // SAFETY: the library wrote `toc_len` entries with null-terminated
        // names at `toc_ptr`, and `out` hasn't been freed.
        archive_toc: unsafe { read_toc(out.toc_ptr, out.toc_len) },
        // SAFETY: the library wrote `ser_manifest_len` manifests at
        // `ser_manifest_ptr`, and `out` hasn't been freed.
        ser_file_manifest: unsafe {
            read_manifests(out.ser_manifest_ptr, out.ser_manifest_len)
        },
        sorted_hashes: sorted_hashes.iter().map(|&hash| hash.into()).collect(),
    }
}

fn assert_matches_rust<H>(ffi: &SerializedData<H>, rust: &SerializedData<H>)
where
    H: Copy + Ord + Debug + Encode,
{
    assert_eq!(ffi.archive_toc, rust.archive_toc);
    assert_eq!(encode(&ffi.ser_file_manifest), encode(&rust.ser_file_manifest));
    assert_eq!(ffi.sorted_hashes, rust.sorted_hashes);

    // a.bin is AAAA + CCCCC and b.bin is AAAA + BBB.
    let toc: Vec<_> = ffi
        .archive_toc
        .iter()
        .map(|entry| (entry.filename.as_str(), entry.uncompressed_size))
        .collect();
    assert_eq!(toc, [("a.bin", 9), ("b.bin", 7), ("c.bin", 0)]);
}

fn status_code(status: SsStatus) -> i32 {
    status as i32
}

#[test]
fn serialize_u64_matches_rust_api() {
    let hashes = [1_u64, u64::MAX, 7];
    let input = host_input::<u64, u64>(hashes);

    let (status, out) = ffi_serialize_u64(&input, |_| {});
    assert_eq!(status_code(status), status_code(SsStatus::Ok));

    // SAFETY: `out` came from the successful call above.
    let ffi = unsafe { read_output::<u64, u64>(out) };
    assert_matches_rust(&ffi, &rust_serialize(hashes));

    // SAFETY: `out` came from the call above and is freed once.
    unsafe { free_serialized_output_u64(out) };
}

#[test]
fn serialize_u128_matches_rust_api() {
    // Hashes that differ in their high bytes, so a byte order mix-up shows.
    let hashes = [1_u128, u128::MAX, 1 << 120];
    let input = host_input::<u128, U128Bytes>(hashes);

    let (status, out) = ffi_serialize_u128(&input, |_| {});
    assert_eq!(status_code(status), status_code(SsStatus::Ok));

    // SAFETY: `out` came from the successful call above.
    let ffi = unsafe { read_output::<U128Bytes, u128>(out) };
    assert_matches_rust(&ffi, &rust_serialize(hashes));

    // SAFETY: `out` came from the call above and is freed once.
    unsafe { free_serialized_output_u128(out) };
}

/// `serialize_rejects_each_null_pointer` covers a null `filenames` array;
/// this is a null entry inside it.
#[test]
fn serialize_rejects_a_null_filename_in_the_array() {
    let hashes = [1_u64, 2, 3];

    let mut input = host_input::<u64, u64>(hashes);
    input.name_ptrs[1] = ptr::null();
    let (status, out) = ffi_serialize_u64(&input, |_| {});
    assert_eq!(status_code(status), status_code(SsStatus::NullArgument));
    assert!(out.is_null());
}

#[test]
fn serialize_rejects_duplicate_filename() {
    let hashes = [1_u64, 2, 3];
    let mut input = host_input::<u64, u64>(hashes);
    input.name_ptrs[2] = input.name_ptrs[0];

    let (status, out) = ffi_serialize_u64(&input, |_| {});

    assert_eq!(status_code(status), status_code(SsStatus::InvalidName));
    assert!(out.is_null());
}

#[test]
fn serialize_rejects_filename_that_is_not_utf8() {
    let hashes = [1_u64, 2, 3];
    let invalid = CString::new([0xff, 0xfe]).unwrap();
    let mut input = host_input::<u64, u64>(hashes);
    input.name_ptrs[0] = invalid.as_ptr();

    let (status, out) = ffi_serialize_u64(&input, |_| {});

    assert_eq!(status_code(status), status_code(SsStatus::InvalidName));
    assert!(out.is_null());
}

/// The signature shared by `build_ssmc_prefix_u64` and
/// `build_ssmc_prefix_u128`.
type BuildPrefixFn<F> = unsafe extern "C" fn(
    *const FFITocEntry,
    *const FFIFileManifestParent<F>,
    usize,
    *const FFICompData,
    *mut *mut FFIVecBytes,
) -> SsStatus;

/// Stands in for what `archive_builder_build_*` returns. The prefix builder
/// only copies these bytes, so they don't have to decode.
fn comp_result() -> CompressionResult {
    let dictionary = b"dictionary bytes".to_vec();
    let enc_chunk_index = b"encoded chunk index".to_vec();

    CompressionResult {
        dictionary_size: dictionary.len() as u64,
        dictionary,
        enc_chunk_index_size: enc_chunk_index.len() as u64,
        enc_chunk_index,
    }
}

/// Points an `FFICompData` at `comp`'s buffers, which the library only
/// reads.
fn ffi_comp_data(comp: &mut CompressionResult) -> FFICompData {
    FFICompData {
        dictionary_data_ptr: comp.dictionary.as_mut_ptr(),
        dictionary_data_len: comp.dictionary.len(),
        dictionary_data_cap: comp.dictionary.capacity(),
        enc_chunk_index_data_ptr: comp.enc_chunk_index.as_mut_ptr(),
        enc_chunk_index_data_len: comp.enc_chunk_index.len(),
        enc_chunk_index_data_cap: comp.enc_chunk_index.capacity(),
    }
}

/// A table of contents a C host builds itself, naming `input`'s files.
fn host_toc<F>(input: &HostInput<F>) -> Vec<FFITocEntry> {
    input
        .name_ptrs
        .iter()
        .map(|&name| FFITocEntry {
            filename: name.cast_mut(),
            uncompressed_size: 0,
        })
        .collect()
}

/// Copies the prefix out and frees it.
///
/// # Safety
///
/// `prefix` must come from a successful `build_ssmc_prefix_*` call and not
/// have been freed.
unsafe fn take_prefix(prefix: *mut FFIVecBytes) -> Vec<u8> {
    // SAFETY: the caller guarantees `prefix` is valid.
    let parts = unsafe { &*prefix };
    // SAFETY: the library wrote `len` bytes at `ptr`.
    let bytes = unsafe { slice::from_raw_parts(parts.ptr, parts.len) }.to_vec();
    // SAFETY: `prefix` is freed once, here.
    unsafe { free_ssmc_prefix(prefix) };
    bytes
}

/// Feeds a serializer result back in the way a host would. Returns that
/// prefix and what `build_ssmc_prefix` gives with `hash_type` for the same
/// files.
///
/// # Safety
///
/// `ser` must come from a successful `serialize_uncompressed_data_*` call
/// and not have been freed.
unsafe fn ffi_and_rust_prefixes<F, H>(
    build: BuildPrefixFn<F>,
    ser: *const FFISerializedOutput<F>,
    hashes: [H; 3],
    hash_type: u8,
) -> (Vec<u8>, Vec<u8>)
where
    H: Copy + Ord + Hash + Display + Encode + Send + Sync + 'static,
{
    let mut comp = comp_result();
    let ffi_comp = ffi_comp_data(&mut comp);
    let mut out = ptr::null_mut();

    // SAFETY: the caller guarantees `ser` is valid.
    let ser = unsafe { &*ser };
    // SAFETY: the TOC and manifests both hold `toc_len` elements.
    let status = unsafe {
        build(
            ser.toc_ptr,
            ser.ser_manifest_ptr,
            ser.toc_len,
            &raw const ffi_comp,
            &raw mut out,
        )
    };
    assert_eq!(status_code(status), status_code(SsStatus::Ok));

    let rust = rust_serialize(hashes);
    let expected = build_ssmc_prefix(
        &rust.archive_toc,
        &rust.ser_file_manifest,
        &comp,
        hash_type,
    )
    .unwrap();

    // SAFETY: `out` came from the successful call above.
    (unsafe { take_prefix(out) }, expected)
}

#[test]
fn build_ssmc_prefix_u64_matches_rust_api() {
    let hashes = [1_u64, u64::MAX, 7];
    let input = host_input::<u64, u64>(hashes);
    let (status, ser) = ffi_serialize_u64(&input, |_| {});
    assert_eq!(status_code(status), status_code(SsStatus::Ok));

    // SAFETY: `ser` came from the successful call above.
    let (ffi, rust) = unsafe {
        ffi_and_rust_prefixes(
            build_ssmc_prefix_u64,
            ser,
            hashes,
            HASH_TYPE_XXH3_64,
        )
    };
    assert_eq!(ffi, rust);
    // SAFETY: `ser` is freed once, here.
    unsafe { free_serialized_output_u64(ser) };
}

#[test]
fn build_ssmc_prefix_u128_matches_rust_api() {
    let hashes = [1_u128, u128::MAX, 1 << 120];
    let input = host_input::<u128, U128Bytes>(hashes);
    let (status, ser) = ffi_serialize_u128(&input, |_| {});
    assert_eq!(status_code(status), status_code(SsStatus::Ok));

    // SAFETY: `ser` came from the successful call above.
    let (ffi, rust) = unsafe {
        ffi_and_rust_prefixes(
            build_ssmc_prefix_u128,
            ser,
            hashes,
            HASH_TYPE_XXH3_128,
        )
    };
    assert_eq!(ffi, rust);
    // SAFETY: `ser` is freed once, here.
    unsafe { free_serialized_output_u128(ser) };
}

/// Changes the TOC or build result before a prefix call.
type PrefixEdit = fn(&mut Vec<FFITocEntry>, &mut FFICompData);

/// Calls `build` on a host-built TOC, `input`'s manifests and `comp`, after
/// `edit` has changed the TOC and build result.
fn ffi_build_prefix<F>(
    build: BuildPrefixFn<F>,
    input: &HostInput<F>,
    edit: impl FnOnce(&mut Vec<FFITocEntry>, &mut FFICompData),
) -> (SsStatus, *mut FFIVecBytes) {
    let mut comp = comp_result();
    let mut ffi_comp = ffi_comp_data(&mut comp);
    let mut toc = host_toc(input);
    edit(&mut toc, &mut ffi_comp);
    let mut out = ptr::null_mut();

    // SAFETY: every pointer points into a live local or `input`, each array
    // holds `input.manifests.len()` elements.
    let status = unsafe {
        build(
            toc.as_ptr(),
            input.manifests.as_ptr(),
            input.manifests.len(),
            &raw const ffi_comp,
            &raw mut out,
        )
    };
    (status, out)
}

fn assert_rejects_null_arguments<F>(
    build: BuildPrefixFn<F>,
    input: &HostInput<F>,
) {
    let cases: [(&str, PrefixEdit); 3] = [
        ("TOC filename", |toc, _| toc[1].filename = ptr::null_mut()),
        ("dictionary", |_, comp| comp.dictionary_data_ptr = ptr::null_mut()),
        ("chunk index", |_, comp| {
            comp.enc_chunk_index_data_ptr = ptr::null_mut();
        }),
    ];
    for (what, edit) in cases {
        let (status, out) = ffi_build_prefix(build, input, edit);
        assert_eq!(
            status_code(status),
            status_code(SsStatus::NullArgument),
            "null {what}"
        );
        assert!(out.is_null(), "null {what}");
    }

    let mut comp = comp_result();
    let ffi_comp = ffi_comp_data(&mut comp);
    let host_toc = host_toc(input);
    let mut out_slot = ptr::null_mut();

    let toc = host_toc.as_ptr();
    let manifests = input.manifests.as_ptr();
    let comp_data = &raw const ffi_comp;
    let out = &raw mut out_slot;
    let calls = [
        ("toc", ptr::null(), manifests, comp_data, out),
        ("manifests", toc, ptr::null(), comp_data, out),
        ("comp_data", toc, manifests, ptr::null(), out),
        ("out_ptr", toc, manifests, comp_data, ptr::null_mut()),
    ];
    for (what, toc, manifests, comp_data, out) in calls {
        // SAFETY: one pointer is null, which the function checks before
        // reading anything; the others point into live locals or `input`.
        let status = unsafe {
            build(toc, manifests, input.manifests.len(), comp_data, out)
        };
        assert_eq!(
            status_code(status),
            status_code(SsStatus::NullArgument),
            "null {what}"
        );
    }
    assert!(out_slot.is_null());
}

#[test]
fn build_ssmc_prefix_rejects_null_arguments() {
    let hashes = [1_u64, 2, 3];
    assert_rejects_null_arguments(build_ssmc_prefix_u64, &host_input(hashes));

    let hashes = [1_u128, 2, 3];
    assert_rejects_null_arguments(build_ssmc_prefix_u128, &host_input(hashes));
}

#[test]
fn build_ssmc_prefix_rejects_filename_that_is_not_utf8() {
    let input = host_input::<u64, u64>([1, 2, 3]);
    let bad_name = CString::new([0xff, 0xfe]).unwrap();

    let (status, out) =
        ffi_build_prefix(build_ssmc_prefix_u64, &input, |toc, _| {
            toc[0].filename = bad_name.as_ptr().cast_mut();
        });
    assert_eq!(status_code(status), status_code(SsStatus::InvalidName));
    assert!(out.is_null());
}

/// Stands in for the compressed data after the prefix. The parser has to
/// ignore it.
const DATA_AFTER_PREFIX: &[u8] = b"compressed chunks";

/// An archive for `FILES` built with the Rust API: the prefix, with a chunk
/// index that decodes, then `DATA_AFTER_PREFIX`.
fn rust_archive<H>(hashes: [H; 3], hash_type: u8) -> Vec<u8>
where
    H: Copy + Ord + Hash + Display + Encode + Send + Sync + 'static,
{
    rust_archive_stored_as(hashes, hash_type, 10)
}

/// [`rust_archive`], with each chunk's stored length in the chunk index
/// `stored_len`.
fn rust_archive_stored_as<H>(hashes: [H; 3], hash_type: u8, stored_len: u32) -> Vec<u8>
where
    H: Copy + Ord + Hash + Display + Encode + Send + Sync + 'static,
{
    let ser = rust_serialize(hashes);
    // Encoded as pairs, which decode as the map the parser reads. The
    // parsers never read the data, so any contiguous locations will do.
    let chunk_index: Vec<(H, ChunkLocation)> = ser
        .sorted_hashes
        .iter()
        .zip(0_u64..)
        .map(|(&hash, i)| {
            (hash, ChunkLocation { offset: i * 10, compressed_length: stored_len })
        })
        .collect();
    let enc_chunk_index = encode(&chunk_index);
    let comp = CompressionResult {
        enc_chunk_index_size: enc_chunk_index.len() as u64,
        enc_chunk_index,
        ..comp_result()
    };

    let mut archive = build_ssmc_prefix(
        &ser.archive_toc,
        &ser.ser_file_manifest,
        &comp,
        hash_type,
    )
    .unwrap();
    archive.extend_from_slice(DATA_AFTER_PREFIX);
    archive
}

/// Where `archive`'s metadata ends and its stored chunks begin.
fn prefix_len(archive: &[u8]) -> usize {
    let header = parse_file_header(&archive[..FileHeader::HEADER_SIZE as usize]).unwrap();
    let start = header.format_data_offset as usize;
    let format_data =
        parse_format_data(&archive[start..start + size_of::<SSMCFormatData>()]).unwrap();
    usize::try_from(format_data.metadata_prefix_end()).unwrap()
}

/// Calls `process_file_in_memory_ffi` on `data` and returns its status. The
/// call must fail, so nothing is written to the output pointer.
fn ffi_process_failure(data: &[u8], window_size: u64) -> SsStatus {
    let name = CString::new("test.bin").unwrap();
    let file = FFIFileData {
        filename: name.as_ptr(),
        file_data: data.as_ptr(),
        file_data_len: data.len(),
    };
    let mut processed = ptr::null_mut();
    // SAFETY: `file` points into `name` and `data`, which outlive the call,
    // and `processed` is a local the call may write to.
    let status = unsafe {
        process_file_in_memory_ffi(file, window_size, &raw mut processed)
    };
    assert!(processed.is_null(), "a failed call returned data");
    status
}

#[test]
fn process_file_in_memory_rejects_invalid_window_size() {
    for window_size in [MIN_WINDOW_SIZE - 1, MAX_WINDOW_SIZE + 1] {
        assert_eq!(
            status_code(ffi_process_failure(b"data", window_size)),
            status_code(SsStatus::InvalidWindowSize),
            "window size {window_size}"
        );
    }
}

#[test]
fn process_file_in_memory_reports_empty_file() {
    assert_eq!(
        status_code(ffi_process_failure(b"", WINDOW_SIZE)),
        status_code(SsStatus::InvalidArgument)
    );
}

/// Chunk sizes for the round trip: 64 to 1024 bytes, averaging 256, so the
/// small test files still split into many chunks.
const WINDOW_SIZE: u64 = 256;
const DICTIONARY_SIZE: u64 = 1024;
const COMPRESSION_LEVEL: i32 = 3;
const WORKER_COUNT: usize = 2;

/// Text-like files for the round trip. `patched.bin` differs from
/// `base.bin` in ten bytes, so most of its chunks are shared.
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

/// What the Rust API gives for `files` before the archive builder: the
/// serialized metadata and every chunk, keyed by hash.
fn rust_serialize_files<H>(
    files: &[(String, Vec<u8>)],
) -> (SerializedData<H>, ChunkStore<H>)
where
    H: Hashable + Ord,
{
    let file_manifest = DashMap::new();
    let mut store: ChunkStore<H> = HashMap::new();

    for (name, data) in files {
        let processed = process_file_in_memory(
            FileData { file_name: name.clone(), file_data: data.clone() },
            WINDOW_SIZE,
        )
        .unwrap()
        .unwrap();
        let (fmp, chunks) = create_file_manifest_and_chunks::<H>(
            &processed.file_data,
            &processed.chunks,
        );
        file_manifest.insert(name.clone(), fmp);
        store.extend(chunks);
    }

    (serialize_uncompressed_data(&file_manifest), store)
}

/// Builds the whole archive for `files` with the Rust API: the prefix,
/// then the compressed data.
fn rust_round_trip_archive<H: HashExports>(
    files: &[(String, Vec<u8>)],
    optimize_dictionary: bool,
) -> Vec<u8> {
    let (ser, store) = rust_serialize_files::<H>(files);

    let total_size = store.values().map(|chunk| chunk.len() as u64).sum();
    let store = Arc::new(store);
    let get_chunks = move |hashes: &[H]| {
        Ok::<_, SpriteShrinkError>(
            hashes.iter().map(|hash| store[hash].clone()).collect()
        )
    };

    let written = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&written);
    let mut builder = ArchiveBuilder::new(
        &ser.sorted_hashes,
        total_size,
        get_chunks,
        move |data: &[u8]| {
            sink.lock().unwrap().extend_from_slice(data);
            Ok::<_, SpriteShrinkError>(())
        },
    );
    builder
        .compression_level(COMPRESSION_LEVEL)
        .dictionary_size(DICTIONARY_SIZE)
        .worker_threads(WORKER_COUNT)
        .optimize_dictionary(optimize_dictionary);
    let comp = builder.build().unwrap();

    let mut archive = build_ssmc_prefix(
        &ser.archive_toc,
        &ser.ser_file_manifest,
        &comp,
        H::HASH_TYPE,
    )
    .unwrap();
    archive.extend_from_slice(&written.lock().unwrap());
    archive
}

/// A test host that lends its chunks to the library's chunk callbacks. It
/// counts the arrays it has lent and not had back, so a test can check the
/// library gives every one back.
trait Lender {
    type Hash: Eq + Hash;

    fn chunks(&self) -> &ChunkStore<Self::Hash>;
    /// The arrays lent and not given back yet.
    fn lent(&self) -> &AtomicUsize;
}

/// What the test host keeps for the archive builder's callbacks: the chunks
/// it lends out, and the compressed data written back.
struct BuildHost<H> {
    chunks: ChunkStore<H>,
    lent: AtomicUsize,
    written: Mutex<Vec<u8>>,
}

impl<H: Eq + Hash> Lender for BuildHost<H> {
    type Hash = H;

    fn chunks(&self) -> &ChunkStore<H> {
        &self.chunks
    }

    fn lent(&self) -> &AtomicUsize {
        &self.lent
    }
}

/// A host with nothing to it but chunks to lend.
struct ChunkHost<H> {
    chunks: ChunkStore<H>,
    lent: AtomicUsize,
}

impl<H> ChunkHost<H> {
    fn new(chunks: ChunkStore<H>) -> Self {
        Self { chunks, lent: AtomicUsize::new(0) }
    }

    fn user_data(&self) -> *mut c_void {
        ptr::from_ref(self).cast_mut().cast()
    }
}

impl<H: Eq + Hash> Lender for ChunkHost<H> {
    type Hash = H;

    fn chunks(&self) -> &ChunkStore<H> {
        &self.chunks
    }

    fn lent(&self) -> &AtomicUsize {
        &self.lent
    }
}

/// Lends the library the host's chunks for `hashes` without copying them.
/// Only the array is allocated, and only `take_back_chunks` frees it, so
/// under Miri a library that freed the host's memory itself fails.
fn lend_chunks<L: Lender>(
    host: &L,
    hashes: impl Iterator<Item = L::Hash>,
) -> FFIChunkDataArray {
    let chunks: Vec<FFIVecBytes> = hashes
        .map(|hash| {
            let chunk = &host.chunks()[&hash];
            FFIVecBytes {
                ptr: chunk.as_ptr().cast_mut(),
                len: chunk.len(),
                cap: chunk.len(),
            }
        })
        .collect();
    let (ptr, len, cap) = into_raw_parts(chunks);
    host.lent().fetch_add(1, Ordering::Relaxed);
    FFIChunkDataArray { ptr, len, cap }
}

/// The type of every chunk callback, with `T` the hash pointer's element.
type GetChunksFn<T> = unsafe extern "C" fn(
    *mut c_void,
    *const T,
    usize,
    *mut FFIChunkDataArray,
) -> i32;

/// The `get_chunks_cb` the u64 exports get from a host `L`.
unsafe extern "C" fn lend_chunks_u64<L: Lender<Hash = u64>>(
    user_data: *mut c_void,
    hashes: *const u64,
    hashes_len: usize,
    out_chunks: *mut FFIChunkDataArray,
) -> i32 {
    // SAFETY: every test using this callback passes an `L` as `user_data`
    // and keeps it alive while the library runs.
    let host = unsafe { &*user_data.cast::<L>() };
    // SAFETY: the library passes `hashes_len` hashes.
    let hashes = unsafe { slice::from_raw_parts(hashes, hashes_len) };
    let chunks = lend_chunks(host, hashes.iter().copied());

    // SAFETY: the library passes a pointer that's valid for writes.
    unsafe { out_chunks.write(chunks) };
    SsCallbackStatus::Ok as i32
}

/// The `get_chunks_cb` the u128 exports get from a host `L`.
unsafe extern "C" fn lend_chunks_u128<L: Lender<Hash = u128>>(
    user_data: *mut c_void,
    hashes: *const u8,
    hashes_len: usize,
    out_chunks: *mut FFIChunkDataArray,
) -> i32 {
    // SAFETY: every test using this callback passes an `L` as `user_data`
    // and keeps it alive while the library runs.
    let host = unsafe { &*user_data.cast::<L>() };
    // SAFETY: the library passes `hashes_len` 16-byte hashes.
    let hashes = unsafe { read_u128_hashes(hashes, hashes_len) };
    let chunks = lend_chunks(host, hashes.into_iter());

    // SAFETY: the library passes a pointer that's valid for writes.
    unsafe { out_chunks.write(chunks) };
    SsCallbackStatus::Ok as i32
}

/// The `free_chunks_cb` every export gets from a host `L`.
unsafe extern "C" fn take_back_chunks<L: Lender>(
    user_data: *mut c_void,
    chunks: FFIChunkDataArray,
) {
    // SAFETY: every test using this callback passes an `L` as `user_data`
    // and keeps it alive while the library runs.
    let host = unsafe { &*user_data.cast::<L>() };
    host.lent().fetch_sub(1, Ordering::Relaxed);
    // SAFETY: `chunks` is an array `lend_chunks` split with
    // `into_raw_parts`. Its entries point into the host's store, so only the
    // array itself is freed.
    drop(unsafe { Vec::from_raw_parts(chunks.ptr, chunks.len, chunks.cap) });
}

/// Reports success without writing an array.
unsafe extern "C" fn chunks_missing<T>(
    _user_data: *mut c_void,
    _hashes: *const T,
    _hashes_len: usize,
    _out_chunks: *mut FFIChunkDataArray,
) -> i32 {
    SsCallbackStatus::Ok as i32
}

/// Asserts that the library gave back every array `host` lent it.
fn assert_all_given_back(host: &impl Lender) {
    assert_eq!(
        host.lent().load(Ordering::Relaxed),
        0,
        "chunk arrays lent and not given back"
    );
}

unsafe extern "C" fn builder_write<H>(
    user_data: *mut c_void,
    data: *const u8,
    data_len: usize,
) -> i32 {
    // SAFETY: the round trip passes a `BuildHost<H>` as `user_data`.
    let host = unsafe { &*user_data.cast::<BuildHost<H>>() };
    // SAFETY: the library passes `data_len` readable bytes at `data`.
    let data = unsafe { slice::from_raw_parts(data, data_len) };

    host.written.lock().unwrap().extend_from_slice(data);
    SsCallbackStatus::Ok as i32
}

/// Signatures of the exports that come in a u64 and a u128 form.
type CreateFn<F> = unsafe extern "C" fn(
    *const CreateFileManifestAndChunksArgs,
    *mut *mut FFIFileManifestChunks<F>,
) -> SsStatus;
type FreeFn<T> = unsafe extern "C" fn(*mut T);
type ArgsFn<A, O> = unsafe extern "C" fn(*const A, *mut *mut O) -> SsStatus;
type SetFn<B, V> = unsafe extern "C" fn(*mut B, V) -> SsStatus;
type BuildFn<B> =
    unsafe extern "C" fn(*mut B, *mut *mut FFICompData) -> SsStatus;

/// One hash width's C exports, implemented on the Rust hash type, so one
/// test body can drive either the u64 or the u128 path. Each export is an
/// associated constant holding a function pointer.
trait HashExports: Hashable + Ord + Debug + Display + Encode {
    /// How the exports pass this hash in structs: `u64` or `U128Bytes`.
    type Ffi: Copy + From<Self> + Into<Self>;
    type SerializeArgs;
    type BuilderArgs;
    type Builder;

    const HASH_TYPE: u8;
    const CREATE: CreateFn<Self::Ffi>;
    const FREE_CREATED: FreeFn<FFIFileManifestChunks<Self::Ffi>>;
    const SERIALIZE: ArgsFn<Self::SerializeArgs, FFISerializedOutput<Self::Ffi>>;
    const FREE_SERIALIZED: FreeFn<FFISerializedOutput<Self::Ffi>>;
    const BUILDER_NEW: ArgsFn<Self::BuilderArgs, Self::Builder>;
    const SET_LEVEL: SetFn<Self::Builder, i32>;
    const SET_DICTIONARY_SIZE: SetFn<Self::Builder, u64>;
    const SET_WORKERS: SetFn<Self::Builder, usize>;
    const BUILD: BuildFn<Self::Builder>;
    const BUILD_PREFIX: BuildPrefixFn<Self::Ffi>;

    fn serialize_args(
        manifests: &[FFIFileManifestParent<Self::Ffi>],
        names: &[*const c_char],
    ) -> Self::SerializeArgs;

    /// Arguments for a builder fed from `ser`, `hashes` and `host`.
    fn builder_args(
        ser: &FFISerializedOutput<Self::Ffi>,
        hashes: &[Self::Ffi],
        file_count: u32,
        host: *mut BuildHost<Self>,
    ) -> Self::BuilderArgs;
}

impl HashExports for u64 {
    type Ffi = u64;
    type SerializeArgs = SerializeUncompressedDataArgsU64;
    type BuilderArgs = ArchiveBuilderArgsU64;
    type Builder = ArchiveBuilderU64;

    const HASH_TYPE: u8 = HASH_TYPE_XXH3_64;
    const CREATE: CreateFn<u64> = create_file_manifest_and_chunks_u64;
    const FREE_CREATED: FreeFn<FFIFileManifestChunks<u64>> =
        free_file_manifest_and_chunks_u64;
    const SERIALIZE: ArgsFn<
        SerializeUncompressedDataArgsU64,
        FFISerializedOutput<u64>,
    > = serialize_uncompressed_data_u64;
    const FREE_SERIALIZED: FreeFn<FFISerializedOutput<u64>> =
        free_serialized_output_u64;
    const BUILDER_NEW: ArgsFn<ArchiveBuilderArgsU64, ArchiveBuilderU64> =
        archive_builder_new_u64;
    const SET_LEVEL: SetFn<ArchiveBuilderU64, i32> =
        archive_builder_set_compression_level_u64;
    const SET_DICTIONARY_SIZE: SetFn<ArchiveBuilderU64, u64> =
        archive_builder_set_dictionary_size_u64;
    const SET_WORKERS: SetFn<ArchiveBuilderU64, usize> =
        archive_builder_set_worker_count_u64;
    const BUILD: BuildFn<ArchiveBuilderU64> = archive_builder_build_u64;
    const BUILD_PREFIX: BuildPrefixFn<u64> = build_ssmc_prefix_u64;

    fn serialize_args(
        manifests: &[FFIFileManifestParent<u64>],
        names: &[*const c_char],
    ) -> SerializeUncompressedDataArgsU64 {
        SerializeUncompressedDataArgsU64 {
            manifest_array_ptr: manifests.as_ptr(),
            filenames: names.as_ptr(),
            manifest_len: manifests.len(),
        }
    }

    fn builder_args(
        ser: &FFISerializedOutput<u64>,
        hashes: &[u64],
        file_count: u32,
        host: *mut BuildHost<u64>,
    ) -> ArchiveBuilderArgsU64 {
        // SAFETY: the caller passes a live host.
        let total_size = unsafe { &*host }
            .chunks
            .values()
            .map(|chunk| chunk.len() as u64)
            .sum();
        ArchiveBuilderArgsU64 {
            manifest_array_ptr: ser.ser_manifest_ptr,
            manifest_len: ser.ser_manifest_len,
            sorted_hashes_array_ptr: hashes.as_ptr(),
            sorted_hashes_len: hashes.len(),
            file_count,
            total_size,
            user_data: host.cast(),
            get_chunks_cb: lend_chunks_u64::<BuildHost<u64>>,
            free_chunks_cb: take_back_chunks::<BuildHost<u64>>,
            write_comp_data_cb: builder_write::<u64>,
        }
    }
}

impl HashExports for u128 {
    type Ffi = U128Bytes;
    type SerializeArgs = SerializeUncompressedDataArgsU128;
    type BuilderArgs = ArchiveBuilderArgsU128;
    type Builder = ArchiveBuilderU128;

    const HASH_TYPE: u8 = HASH_TYPE_XXH3_128;
    const CREATE: CreateFn<U128Bytes> = create_file_manifest_and_chunks_u128;
    const FREE_CREATED: FreeFn<FFIFileManifestChunks<U128Bytes>> =
        free_file_manifest_and_chunks_u128;
    const SERIALIZE: ArgsFn<
        SerializeUncompressedDataArgsU128,
        FFISerializedOutput<U128Bytes>,
    > = serialize_uncompressed_data_u128;
    const FREE_SERIALIZED: FreeFn<FFISerializedOutput<U128Bytes>> =
        free_serialized_output_u128;
    const BUILDER_NEW: ArgsFn<ArchiveBuilderArgsU128, ArchiveBuilderU128> =
        archive_builder_new_u128;
    const SET_LEVEL: SetFn<ArchiveBuilderU128, i32> =
        archive_builder_set_compression_level_u128;
    const SET_DICTIONARY_SIZE: SetFn<ArchiveBuilderU128, u64> =
        archive_builder_set_dictionary_size_u128;
    const SET_WORKERS: SetFn<ArchiveBuilderU128, usize> =
        archive_builder_set_worker_count_u128;
    const BUILD: BuildFn<ArchiveBuilderU128> = archive_builder_build_u128;
    const BUILD_PREFIX: BuildPrefixFn<U128Bytes> = build_ssmc_prefix_u128;

    fn serialize_args(
        manifests: &[FFIFileManifestParent<U128Bytes>],
        names: &[*const c_char],
    ) -> SerializeUncompressedDataArgsU128 {
        SerializeUncompressedDataArgsU128 {
            manifest_array_ptr: manifests.as_ptr(),
            filenames: names.as_ptr(),
            manifest_len: manifests.len(),
        }
    }

    fn builder_args(
        ser: &FFISerializedOutput<U128Bytes>,
        hashes: &[U128Bytes],
        file_count: u32,
        host: *mut BuildHost<u128>,
    ) -> ArchiveBuilderArgsU128 {
        // SAFETY: the caller passes a live host.
        let total_size = unsafe { &*host }
            .chunks
            .values()
            .map(|chunk| chunk.len() as u64)
            .sum();
        ArchiveBuilderArgsU128 {
            manifest_array_ptr: ser.ser_manifest_ptr,
            manifest_len: ser.ser_manifest_len,
            // `U128Bytes` is `#[repr(C)]` around `[u8; 16]`, so the hashes
            // are already the 16 little-endian bytes per hash the builder
            // reads.
            sorted_hashes_array_ptr: hashes.as_ptr().cast(),
            sorted_hashes_len: hashes.len(),
            file_count,
            total_size,
            user_data: host.cast(),
            get_chunks_cb: lend_chunks_u128::<BuildHost<u128>>,
            free_chunks_cb: take_back_chunks::<BuildHost<u128>>,
            write_comp_data_cb: builder_write::<u128>,
        }
    }
}

/// Runs the part of a C host's archive path that comes before the builder:
/// process and chunk each file, then serialize. Hands `then` the serialized
/// output and every chunk, keyed by hash, and frees everything afterwards.
/// Nothing here calls zstd, so Miri can run it.
fn ffi_serialize_files<K: HashExports, R>(
    files: &[(String, Vec<u8>)],
    then: impl FnOnce(&FFISerializedOutput<K::Ffi>, ChunkStore<K>) -> R,
) -> R {
    let names: Vec<CString> = files
        .iter()
        .map(|(name, _)| CString::new(name.as_str()).unwrap())
        .collect();
    let mut chunks: ChunkStore<K> = HashMap::new();
    let mut file_chunks = Vec::new();

    for (name, (_, data)) in names.iter().zip(files) {
        let file = FFIFileData {
            filename: name.as_ptr(),
            file_data: data.as_ptr(),
            file_data_len: data.len(),
        };
        let mut processed = ptr::null_mut();
        // SAFETY: `file` points into `name` and `data`, which outlive the
        // call, and `processed` is a local.
        let status = unsafe {
            process_file_in_memory_ffi(file, WINDOW_SIZE, &raw mut processed)
        };
        assert_ok(status);

        // SAFETY: `processed` came from the successful call above.
        let processed_ref = unsafe { &*processed };
        let args = CreateFileManifestAndChunksArgs {
            file_name_ptr: name.as_ptr(),
            file_data_array_ptr: processed_ref.file_data,
            file_data_len: processed_ref.file_data_len,
            chunks_array_ptr: processed_ref.chunks,
            chunks_len: processed_ref.chunks_len,
        };
        let mut manifest_chunks = ptr::null_mut();
        // SAFETY: `args` points into `name` and `processed`, which are both
        // still live, and `manifest_chunks` is a local.
        let status = unsafe {
            K::CREATE(&raw const args, &raw mut manifest_chunks)
        };
        assert_ok(status);
        // SAFETY: `processed` came from `process_file_in_memory_ffi` and is
        // freed once, here.
        unsafe { free_processed_file_data_ffi(processed) };

        // SAFETY: `manifest_chunks` came from the successful call above.
        let manifest_chunks_ref = unsafe { &*manifest_chunks };
        // SAFETY: the library wrote `hashed_chunks_len` chunks at
        // `hashed_chunks`.
        let hashed_chunks = unsafe {
            slice::from_raw_parts(
                manifest_chunks_ref.hashed_chunks,
                manifest_chunks_ref.hashed_chunks_len,
            )
        };
        for chunk in hashed_chunks {
            // SAFETY: the library wrote `chunk_data_len` bytes at
            // `chunk_data` for each chunk.
            let bytes = unsafe {
                slice::from_raw_parts(chunk.chunk_data, chunk.chunk_data_len)
            };
            chunks.entry(chunk.hash.into()).or_insert_with(|| bytes.to_vec());
        }
        file_chunks.push(manifest_chunks);
    }

    let manifests: Vec<FFIFileManifestParent<K::Ffi>> = file_chunks
        .iter()
        .map(|&manifest_chunks| {
            // SAFETY: each pointer came from a successful `K::CREATE` call
            // and isn't freed yet.
            let fmp = unsafe { &(*manifest_chunks).fmp };
            FFIFileManifestParent {
                chunk_metadata: fmp.chunk_metadata,
                chunk_metadata_len: fmp.chunk_metadata_len,
                chunk_metadata_cap: fmp.chunk_metadata_cap,
            }
        })
        .collect();
    let name_ptrs: Vec<*const c_char> =
        names.iter().map(|name| name.as_ptr()).collect();
    let ser_args = K::serialize_args(&manifests, &name_ptrs);
    let mut ser = ptr::null_mut();
    // SAFETY: `ser_args` points into `manifests` and `name_ptrs`, which
    // outlive the call, and `ser` is a local.
    let status = unsafe { K::SERIALIZE(&raw const ser_args, &raw mut ser) };
    assert_ok(status);

    // SAFETY: `ser` came from the successful call above and is freed only
    // after `then` returns.
    let result = then(unsafe { &*ser }, chunks);

    // SAFETY: `ser` came from `K::SERIALIZE` and is freed once, here.
    unsafe { K::FREE_SERIALIZED(ser) };
    for manifest_chunks in file_chunks {
        // SAFETY: each pointer came from `K::CREATE` and is freed once,
        // here.
        unsafe { K::FREE_CREATED(manifest_chunks) };
    }
    result
}

/// Builds the whole archive for `files` through the C exports, the way a C
/// host would: process and chunk each file, serialize, compress, then build
/// the prefix and put it in front of the compressed data. `configure` runs
/// after the standard settings, just before the build.
///
/// The builder gets its own copy of the sorted hashes, which is overwritten
/// and freed as soon as the builder exists. The exports say a host may free
/// that array once `new` returns, so a builder that kept reading it would
/// build the wrong archive.
fn ffi_round_trip_archive<K: HashExports>(
    files: &[(String, Vec<u8>)],
    configure: impl FnOnce(*mut K::Builder),
) -> Vec<u8> {
    ffi_serialize_files::<K, _>(files, |ser, chunks| {
        let mut host = BuildHost {
            chunks,
            lent: AtomicUsize::new(0),
            written: Mutex::new(Vec::new()),
        };
        let file_count = u32::try_from(files.len()).unwrap();
        // SAFETY: the library wrote `sorted_hashes_len` hashes at
        // `sorted_hashes_ptr`, and `ser` isn't freed until this closure
        // returns.
        let mut hashes = unsafe {
            slice::from_raw_parts(ser.sorted_hashes_ptr, ser.sorted_hashes_len)
        }
        .to_vec();
        let builder_args =
            K::builder_args(ser, &hashes, file_count, &raw mut host);
        let mut builder = ptr::null_mut();
        // SAFETY: `builder_args` points into `ser`, `hashes` and `host`. All
        // three are live for the call, and `ser` and `host` outlive the
        // builder, which is all the exports ask. `builder` is a local.
        assert_ok(unsafe {
            K::BUILDER_NEW(&raw const builder_args, &raw mut builder)
        });
        // Every entry becomes the first hash, so a builder still reading
        // this array would compress one chunk over and over.
        let first = hashes[0];
        hashes.fill(first);
        drop(hashes);

        // SAFETY: `builder` came from `K::BUILDER_NEW` and hasn't been built
        // or freed.
        assert_ok(unsafe { K::SET_LEVEL(builder, COMPRESSION_LEVEL) });
        // SAFETY: `builder` came from `K::BUILDER_NEW` and hasn't been built
        // or freed.
        assert_ok(unsafe { K::SET_DICTIONARY_SIZE(builder, DICTIONARY_SIZE) });
        // SAFETY: `builder` came from `K::BUILDER_NEW` and hasn't been built
        // or freed.
        assert_ok(unsafe { K::SET_WORKERS(builder, WORKER_COUNT) });
        configure(builder);

        let mut comp = ptr::null_mut();
        // SAFETY: `builder` came from `K::BUILDER_NEW` and hasn't been built
        // or freed; building consumes it. `comp` is a local.
        assert_ok(unsafe { K::BUILD(builder, &raw mut comp) });
        assert_all_given_back(&host);

        let mut prefix = ptr::null_mut();
        // SAFETY: the TOC and manifests in `ser` both hold `toc_len`
        // elements, `comp` came from the successful build above, and
        // `prefix` is a local.
        assert_ok(unsafe {
            K::BUILD_PREFIX(
                ser.toc_ptr,
                ser.ser_manifest_ptr,
                ser.toc_len,
                comp,
                &raw mut prefix,
            )
        });

        // SAFETY: `prefix` came from the successful call above.
        let mut archive = unsafe { take_prefix(prefix) };
        archive.extend_from_slice(&host.written.lock().unwrap());

        // SAFETY: `comp` came from `K::BUILD` and is freed once, here.
        unsafe { archive_data_free(comp) };
        archive
    })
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

fn assert_round_trip_matches_rust<K: HashExports>() {
    let files = round_trip_files();

    assert_bytes_eq(
        &ffi_round_trip_archive::<K>(&files, |_| {}),
        &rust_round_trip_archive::<K>(&files, false),
        "archive built through the C exports",
    );
}

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn ffi_round_trip_archive_u64_matches_rust_api() {
    assert_round_trip_matches_rust::<u64>();
}

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn ffi_round_trip_archive_u128_matches_rust_api() {
    assert_round_trip_matches_rust::<u128>();
}

/// Checks the C path up to the builder against the Rust API. This is the
/// part of the round trip Miri can run.
fn assert_serialized_files_match_rust<K: HashExports>() {
    let files = round_trip_files();
    let (rust, rust_chunks) = rust_serialize_files::<K>(&files);

    ffi_serialize_files::<K, _>(&files, |ser, chunks| {
        // SAFETY: `ser` came from a successful serialize call and is freed
        // only after this closure returns.
        let ffi: SerializedData<K> = unsafe { read_output(ptr::from_ref(ser)) };
        assert_eq!(ffi.archive_toc, rust.archive_toc);
        assert_eq!(
            encode(&ffi.ser_file_manifest),
            encode(&rust.ser_file_manifest)
        );
        assert_eq!(ffi.sorted_hashes, rust.sorted_hashes);
        assert_eq!(chunks, rust_chunks);
    });
}

#[test]
fn ffi_serialized_files_u64_match_rust_api() {
    assert_serialized_files_match_rust::<u64>();
}

#[test]
fn ffi_serialized_files_u128_match_rust_api() {
    assert_serialized_files_match_rust::<u128>();
}

#[test]
fn u128_bytes_round_trip_as_little_endian() {
    for value in [0, 1, 1 << 64, u128::MAX, 0x0f0e_0d0c_0b0a_0908_0706_0504_0302_0100]
    {
        let bytes = U128Bytes::from(value);
        assert_eq!(bytes.bytes, value.to_le_bytes(), "{value:#x}");
        assert_eq!(u128::from(bytes), value, "{value:#x}");
    }
}

fn assert_round_trip_extracts_original_files<K: HashExports>() {
    let mut files = round_trip_files();
    let archive = ffi_round_trip_archive::<K>(&files, |_| {});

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
            assert_bytes_eq(&opened.write(file).unwrap(), original, &format!("{how:?}: {name}"));

            // Read through a reader in pieces of an odd length, last piece
            // first, so most reads start inside a chunk another read
            // decoded.
            let mut reader = opened.reader(file).unwrap();
            let mut read = vec![0; original.len()];
            let pieces: Vec<usize> = (0..original.len()).step_by(1000).collect();
            for &start in pieces.iter().rev() {
                let end = (start + 1000).min(original.len());
                read[start..end].copy_from_slice(&reader.read(start as u64, end - start).unwrap());
            }
            assert_bytes_eq(&read, original, &format!("{how:?}: {name}, in pieces"));
            // Then whole, so the chunks at the end, which the reader has
            // dropped from its cache by now, are decoded again.
            let whole = reader.read(0, original.len()).unwrap();
            assert_bytes_eq(&whole, original, &format!("{how:?}: {name}, whole"));
        }
    }
}

/// Flips one bit at a time across the compressed chunks of an archive and
/// extracts it each time.
fn assert_damaged_chunks_are_never_extracted<K: HashExports>() {
    let mut files = round_trip_files();
    let archive = ffi_round_trip_archive::<K>(&files, |_| {});
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut damaged_count = 0;
    // Every 7th byte, cycling through the bits, keeps the run short.
    for (step, index) in (prefix_len(&archive)..archive.len())
        .step_by(7)
        .enumerate()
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
fn ffi_damaged_chunks_are_never_extracted_u64() {
    assert_damaged_chunks_are_never_extracted::<u64>();
}

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn ffi_damaged_chunks_are_never_extracted_u128() {
    assert_damaged_chunks_are_never_extracted::<u128>();
}

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn ffi_round_trip_u64_extracts_original_files() {
    assert_round_trip_extracts_original_files::<u64>();
}

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn ffi_round_trip_u128_extracts_original_files() {
    assert_round_trip_extracts_original_files::<u128>();
}

// Seeking

// Hashes passed to callbacks

/// Reads the 16-byte little-endian hashes the u128 exports pass callbacks.
///
/// # Safety
///
/// `hashes` must point to `len` hashes, `16 * len` readable bytes.
unsafe fn read_u128_hashes(hashes: *const u8, len: usize) -> Vec<u128> {
    // SAFETY: the caller guarantees `16 * len` readable bytes.
    let bytes = unsafe { slice::from_raw_parts(hashes, len * 16) };
    let (hashes, _) = bytes.as_chunks::<16>();
    hashes.iter().map(|hash| u128::from_le_bytes(*hash)).collect()
}

// Verifying a file

struct VerifyHost<H> {
    chunks: ChunkStore<H>,
    lent: AtomicUsize,
    progress: AtomicU64,
}

impl<H: Eq + Hash> Lender for VerifyHost<H> {
    type Hash = H;

    fn chunks(&self) -> &ChunkStore<H> {
        &self.chunks
    }

    fn lent(&self) -> &AtomicUsize {
        &self.lent
    }
}

impl<H: Copy + Eq + Hash> VerifyHost<H> {
    fn new(hashes: [H; 3]) -> Self {
        Self {
            chunks: hashes
                .into_iter()
                .zip(CHUNKS)
                .map(|(hash, chunk)| (hash, chunk.to_vec()))
                .collect(),
            lent: AtomicUsize::new(0),
            progress: AtomicU64::new(0),
        }
    }
}

unsafe extern "C" fn verify_progress<H>(user_data: *mut c_void, bytes: u64) {
    // SAFETY: these tests pass a `VerifyHost<H>` as `user_data`.
    let host = unsafe { &*user_data.cast::<VerifyHost<H>>() };
    host.progress.fetch_add(bytes, Ordering::Relaxed);
}

/// The bytes of `FILES[index]` and their verification hash.
fn file_and_hash(index: usize) -> (Vec<u8>, [u8; 64]) {
    let data: Vec<u8> = FILES[index].1
        .iter()
        .flat_map(|&i| CHUNKS[i].iter().copied())
        .collect();
    let hash = Sha512::digest(&data).into();
    (data, hash)
}

/// Verifies `FILES[index]` against `veri_hash`, fetching chunks with
/// `get_chunks_cb`, and returns the status and the progress reported.
fn ffi_verify_u64(
    index: usize,
    veri_hash: &[u8; 64],
    get_chunks_cb: GetChunksFn<u64>,
) -> (i32, u64) {
    let input = host_input::<u64, u64>(HASHES_U64);
    let host = VerifyHost::new(HASHES_U64);
    let args = VerifySingleFileArgsU64 {
        filename: input.name_ptrs[index],
        file_manifest_parent: &raw const input.manifests[index],
        veri_hash_array_ptr: veri_hash.as_ptr(),
        user_data: ptr::from_ref(&host).cast_mut().cast(),
        get_chunks_cb,
        free_chunks_cb: take_back_chunks::<VerifyHost<u64>>,
        progress_cb: verify_progress::<u64>,
    };
    // SAFETY: `args` points into `input`, `veri_hash` and `host`, which all
    // outlive the call.
    let status = unsafe { verify_single_file_u64(&raw const args) };
    assert_all_given_back(&host);
    (status_code(status), host.progress.load(Ordering::Relaxed))
}

/// The u128 form of [`ffi_verify_u64`].
fn ffi_verify_u128(
    index: usize,
    veri_hash: &[u8; 64],
    get_chunks_cb: GetChunksFn<u8>,
) -> (i32, u64) {
    let input = host_input::<u128, U128Bytes>(HASHES_U128);
    let host = VerifyHost::new(HASHES_U128);
    let args = VerifySingleFileArgsU128 {
        filename: input.name_ptrs[index],
        file_manifest_parent: &raw const input.manifests[index],
        veri_hash_array_ptr: veri_hash.as_ptr(),
        user_data: ptr::from_ref(&host).cast_mut().cast(),
        get_chunks_cb,
        free_chunks_cb: take_back_chunks::<VerifyHost<u128>>,
        progress_cb: verify_progress::<u128>,
    };
    // SAFETY: `args` points into `input`, `veri_hash` and `host`, which all
    // outlive the call.
    let status = unsafe { verify_single_file_u128(&raw const args) };
    assert_all_given_back(&host);
    (status_code(status), host.progress.load(Ordering::Relaxed))
}

const LEND_U64: GetChunksFn<u64> = lend_chunks_u64::<VerifyHost<u64>>;
const LEND_U128: GetChunksFn<u8> = lend_chunks_u128::<VerifyHost<u128>>;

#[test]
fn verify_single_file_accepts_the_right_hash() {
    for index in [0, 1, 2] {
        let (data, hash) = file_and_hash(index);
        let ok = status_code(SsStatus::Ok);
        let len = data.len() as u64;

        assert_eq!(
            ffi_verify_u64(index, &hash, LEND_U64),
            (ok, len),
            "u64 file {index}"
        );
        assert_eq!(
            ffi_verify_u128(index, &hash, LEND_U128),
            (ok, len),
            "u128 file {index}"
        );
    }
}

#[test]
fn verify_single_file_rejects_the_wrong_hash() {
    let (_, mut hash) = file_and_hash(0);
    hash[63] ^= 1;
    let mismatch = status_code(SsStatus::VerificationFailed);

    assert_eq!(ffi_verify_u64(0, &hash, LEND_U64).0, mismatch);
    assert_eq!(ffi_verify_u128(0, &hash, LEND_U128).0, mismatch);
}

#[test]
fn verify_single_file_reports_a_failing_or_cancelling_callback() {
    let (_, hash) = file_and_hash(0);
    let error = status_code(SsStatus::CallbackError);
    let cancelled = status_code(SsStatus::Cancelled);

    assert_eq!(ffi_verify_u64(0, &hash, chunks_fail::<u64>), (error, 0));
    assert_eq!(ffi_verify_u128(0, &hash, chunks_fail::<u8>), (error, 0));
    assert_eq!(ffi_verify_u64(0, &hash, chunks_cancel::<u64>), (cancelled, 0));
    assert_eq!(ffi_verify_u128(0, &hash, chunks_cancel::<u8>), (cancelled, 0));
}

#[test]
fn verify_single_file_rejects_a_missing_chunk_array() {
    let (_, hash) = file_and_hash(0);
    let error = status_code(SsStatus::CallbackError);

    assert_eq!(ffi_verify_u64(0, &hash, chunks_missing::<u64>), (error, 0));
    assert_eq!(ffi_verify_u128(0, &hash, chunks_missing::<u8>), (error, 0));
}

// Estimating compression

/// The unique chunks of `round_trip_files`, their sorted hashes and their
/// total size.
fn compression_input<H>() -> (ChunkStore<H>, Vec<H>, u64)
where
    H: Hashable + Ord,
{
    let mut store = HashMap::new();
    for (name, data) in round_trip_files() {
        let processed = process_file_in_memory(
            FileData { file_name: name, file_data: data },
            WINDOW_SIZE,
        )
        .unwrap()
        .unwrap();
        let (_, chunks) = create_file_manifest_and_chunks::<H>(
            &processed.file_data,
            &processed.chunks,
        );
        store.extend(chunks);
    }
    let mut hashes: Vec<H> = store.keys().copied().collect();
    hashes.sort_unstable();
    let total = store.values().map(|chunk| chunk.len() as u64).sum();
    (store, hashes, total)
}

/// What `test_compression` returns for the same input.
fn rust_estimate<H>(store: ChunkStore<H>, hashes: &[H], total: u64) -> u64
where
    H: Hashable + Encode,
{
    let store = Arc::new(store);
    let get_chunks = move |wanted: &[H]| {
        Ok::<_, SpriteShrinkError>(
            wanted.iter().map(|hash| store[hash].clone()).collect()
        )
    };
    test_compression(
        hashes,
        total,
        WORKER_COUNT,
        usize::try_from(DICTIONARY_SIZE).unwrap(),
        COMPRESSION_LEVEL,
        get_chunks,
    )
    .unwrap() as u64
}

unsafe extern "C" fn chunks_fail<T>(
    _user_data: *mut c_void,
    _hashes: *const T,
    _hashes_len: usize,
    _out_chunks: *mut FFIChunkDataArray,
) -> i32 {
    // Not one of the enum's values: any value but OK or CANCELLED fails.
    1
}

unsafe extern "C" fn chunks_cancel<T>(
    _user_data: *mut c_void,
    _hashes: *const T,
    _hashes_len: usize,
    _out_chunks: *mut FFIChunkDataArray,
) -> i32 {
    SsCallbackStatus::Cancelled as i32
}

/// Runs `test_compression_u64` with `get_chunks_cb` over `host`.
fn ffi_estimate_u64(
    host: &ChunkHost<u64>,
    hashes: &[u64],
    total: u64,
    get_chunks_cb: GetChunksFn<u64>,
) -> (i32, u64) {
    let args = TestCompressionArgsU64 {
        total_data_size: total,
        sorted_hashes_array_ptr: hashes.as_ptr(),
        sorted_hashes_len: hashes.len(),
        worker_count: WORKER_COUNT,
        dictionary_size: usize::try_from(DICTIONARY_SIZE).unwrap(),
        compression_level: COMPRESSION_LEVEL,
        user_data: host.user_data(),
        get_chunks_cb,
        free_chunks_cb: take_back_chunks::<ChunkHost<u64>>,
    };
    let mut size = 0;
    // SAFETY: `args` points into `hashes` and `host`, which outlive the
    // call, and `size` is a local.
    let status = unsafe { test_compression_u64(&raw const args, &raw mut size) };
    assert_all_given_back(host);
    (status_code(status), size)
}

/// The u128 form of [`ffi_estimate_u64`].
fn ffi_estimate_u128(
    host: &ChunkHost<u128>,
    hashes: &[u128],
    total: u64,
    get_chunks_cb: GetChunksFn<u8>,
) -> (i32, u64) {
    let hash_bytes: Vec<u8> =
        hashes.iter().flat_map(|hash| hash.to_le_bytes()).collect();
    let args = TestCompressionArgsU128 {
        total_data_size: total,
        sorted_hashes_array_ptr: hash_bytes.as_ptr(),
        sorted_hashes_len: hashes.len(),
        worker_count: WORKER_COUNT,
        dictionary_size: usize::try_from(DICTIONARY_SIZE).unwrap(),
        compression_level: COMPRESSION_LEVEL,
        user_data: host.user_data(),
        get_chunks_cb,
        free_chunks_cb: take_back_chunks::<ChunkHost<u128>>,
    };
    let mut size = 0;
    // SAFETY: `args` points into `hash_bytes` and `host`, which outlive the
    // call, and `size` is a local.
    let status = unsafe { test_compression_u128(&raw const args, &raw mut size) };
    assert_all_given_back(host);
    (status_code(status), size)
}

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn test_compression_u64_matches_rust_api() {
    let (store, hashes, total) = compression_input::<u64>();
    let expected = rust_estimate(store.clone(), &hashes, total);
    let host = ChunkHost::new(store);

    let (status, size) = ffi_estimate_u64(
        &host, &hashes, total, lend_chunks_u64::<ChunkHost<u64>>,
    );

    assert_eq!(status, status_code(SsStatus::Ok));
    assert_eq!(size, expected);
}

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn test_compression_u128_matches_rust_api() {
    let (store, hashes, total) = compression_input::<u128>();
    let expected = rust_estimate(store.clone(), &hashes, total);
    let host = ChunkHost::new(store);

    let (status, size) = ffi_estimate_u128(
        &host, &hashes, total, lend_chunks_u128::<ChunkHost<u128>>,
    );

    assert_eq!(status, status_code(SsStatus::Ok));
    assert_eq!(size, expected);
}

/// Runs both widths' estimate over an empty host with the given callbacks
/// and returns the two statuses.
fn ffi_estimate_empty(
    get_u64: GetChunksFn<u64>,
    get_u128: GetChunksFn<u8>,
) -> [i32; 2] {
    [
        ffi_estimate_u64(&ChunkHost::new(HashMap::new()), &[1, 2], 8, get_u64).0,
        ffi_estimate_u128(&ChunkHost::new(HashMap::new()), &[1, 2], 8, get_u128).0,
    ]
}

#[test]
fn test_compression_reports_a_failing_callback() {
    let error = status_code(SsStatus::CallbackError);
    assert_eq!(
        ffi_estimate_empty(chunks_fail::<u64>, chunks_fail::<u8>),
        [error; 2]
    );
}

#[test]
fn test_compression_reports_a_cancelling_callback() {
    let cancelled = status_code(SsStatus::Cancelled);
    assert_eq!(
        ffi_estimate_empty(chunks_cancel::<u64>, chunks_cancel::<u8>),
        [cancelled; 2]
    );
}

#[test]
fn test_compression_rejects_a_missing_chunk_array() {
    let error = status_code(SsStatus::CallbackError);
    assert_eq!(
        ffi_estimate_empty(chunks_missing::<u64>, chunks_missing::<u8>),
        [error; 2]
    );
}

// Configuring and releasing a builder

unsafe extern "C" fn free_nothing(
    _user_data: *mut c_void,
    _chunks: FFIChunkDataArray,
) {}

unsafe extern "C" fn write_nothing(
    _user_data: *mut c_void,
    _data: *const u8,
    _data_len: usize,
) -> i32 {
    SsCallbackStatus::Error as i32
}

extern "C" fn ignore_progress(_progress: FFIProgress, _user_data: *mut c_void) {}

fn assert_ok(status: SsStatus) {
    assert_eq!(status_code(status), status_code(SsStatus::Ok));
}

/// Arguments for a u64 builder that's configured but never built, so its
/// callbacks don't run.
fn unbuilt_builder_args_u64(
    input: &HostInput<u64>,
    hashes: &[u64],
) -> ArchiveBuilderArgsU64 {
    ArchiveBuilderArgsU64 {
        manifest_array_ptr: input.manifests.as_ptr(),
        manifest_len: input.manifests.len(),
        sorted_hashes_array_ptr: hashes.as_ptr(),
        sorted_hashes_len: hashes.len(),
        file_count: u32::try_from(input.manifests.len()).unwrap(),
        total_size: 12,
        user_data: ptr::null_mut(),
        get_chunks_cb: chunks_fail::<u64>,
        free_chunks_cb: free_nothing,
        write_comp_data_cb: write_nothing,
    }
}

/// The u128 form of [`unbuilt_builder_args_u64`]. `hashes` holds 16
/// little-endian bytes per hash.
fn unbuilt_builder_args_u128(
    input: &HostInput<U128Bytes>,
    hashes: &[u8],
) -> ArchiveBuilderArgsU128 {
    ArchiveBuilderArgsU128 {
        manifest_array_ptr: input.manifests.as_ptr(),
        manifest_len: input.manifests.len(),
        sorted_hashes_array_ptr: hashes.as_ptr(),
        sorted_hashes_len: hashes.len() / size_of::<u128>(),
        file_count: u32::try_from(input.manifests.len()).unwrap(),
        total_size: 12,
        user_data: ptr::null_mut(),
        get_chunks_cb: chunks_fail::<u8>,
        free_chunks_cb: free_nothing,
        write_comp_data_cb: write_nothing,
    }
}

#[test]
fn a_u64_builder_can_be_configured_and_freed_without_building() {
    let input = host_input::<u64, u64>(HASHES_U64);
    let hashes = HASHES_U64;
    let args = unbuilt_builder_args_u64(&input, &hashes);
    let mut builder: *mut ArchiveBuilderU64 = ptr::null_mut();

    // SAFETY: `args` points into `input` and `hashes`, which outlive the
    // builder, and `builder` is a local.
    assert_ok(unsafe {
        archive_builder_new_u64(&raw const args, &raw mut builder)
    });
    // SAFETY: `builder` came from `archive_builder_new_u64` and isn't freed
    // until the end of this test.
    assert_ok(unsafe { archive_builder_set_compression_level_u64(builder, 3) });
    // SAFETY: `builder` came from `archive_builder_new_u64` and isn't freed
    // until the end of this test.
    assert_ok(unsafe { archive_builder_set_dictionary_size_u64(builder, 1024) });
    // SAFETY: `builder` came from `archive_builder_new_u64` and isn't freed
    // until the end of this test.
    assert_ok(unsafe { archive_builder_set_worker_count_u64(builder, 2) });
    // SAFETY: `builder` came from `archive_builder_new_u64` and isn't freed
    // until the end of this test.
    assert_ok(unsafe { archive_builder_set_optimize_dictionary_u64(builder, true) });
    // SAFETY: `builder` came from `archive_builder_new_u64` and isn't freed
    // until the end of this test. `ignore_progress` never reads the null
    // `user_data`, and this builder is never built, so it isn't called.
    assert_ok(unsafe {
        archive_builder_set_c_progress_u64(
            builder,
            ignore_progress,
            ptr::null_mut(),
        )
    });
    // SAFETY: `builder` hasn't been built, and is freed once, here.
    unsafe { archive_builder_free_u64(builder) };
}

#[test]
fn a_u128_builder_can_be_configured_and_freed_without_building() {
    let input = host_input::<u128, U128Bytes>(HASHES_U128);
    let hashes: Vec<u8> = HASHES_U128
        .iter()
        .flat_map(|hash| hash.to_le_bytes())
        .collect();
    let args = unbuilt_builder_args_u128(&input, &hashes);
    let mut builder: *mut ArchiveBuilderU128 = ptr::null_mut();

    // SAFETY: `args` points into `input` and `hashes`, which outlive the
    // builder, and `builder` is a local.
    assert_ok(unsafe {
        archive_builder_new_u128(&raw const args, &raw mut builder)
    });
    // SAFETY: `builder` came from `archive_builder_new_u128` and isn't freed
    // until the end of this test.
    assert_ok(unsafe { archive_builder_set_compression_level_u128(builder, 3) });
    // SAFETY: `builder` came from `archive_builder_new_u128` and isn't freed
    // until the end of this test.
    assert_ok(unsafe { archive_builder_set_dictionary_size_u128(builder, 1024) });
    // SAFETY: `builder` came from `archive_builder_new_u128` and isn't freed
    // until the end of this test.
    assert_ok(unsafe { archive_builder_set_worker_count_u128(builder, 2) });
    // SAFETY: `builder` came from `archive_builder_new_u128` and isn't freed
    // until the end of this test.
    assert_ok(unsafe { archive_builder_set_optimize_dictionary_u128(builder, true) });
    // SAFETY: `builder` came from `archive_builder_new_u128` and isn't freed
    // until the end of this test. `ignore_progress` never reads the null
    // `user_data`, and this builder is never built, so it isn't called.
    assert_ok(unsafe {
        archive_builder_set_c_progress_u128(
            builder,
            ignore_progress,
            ptr::null_mut(),
        )
    });
    // SAFETY: `builder` hasn't been built, and is freed once, here.
    unsafe { archive_builder_free_u128(builder) };
}

#[test]
fn archive_builder_rejects_a_missing_chunk_array() {
    let error = status_code(SsStatus::CallbackError);

    let input = host_input::<u64, u64>(HASHES_U64);
    let hashes = HASHES_U64;
    let args = ArchiveBuilderArgsU64 {
        get_chunks_cb: chunks_missing::<u64>,
        ..unbuilt_builder_args_u64(&input, &hashes)
    };
    let mut builder = ptr::null_mut();
    // SAFETY: `args` points into `input` and `hashes`, which outlive the
    // builder, and `builder` is a local.
    assert_ok(unsafe {
        archive_builder_new_u64(&raw const args, &raw mut builder)
    });
    let mut comp = ptr::null_mut();
    // SAFETY: `builder` came from `archive_builder_new_u64` and hasn't been
    // built or freed; building consumes it. `comp` is a local.
    let status = unsafe { archive_builder_build_u64(builder, &raw mut comp) };
    assert_eq!(status_code(status), error, "u64");
    assert!(comp.is_null());

    let input = host_input::<u128, U128Bytes>(HASHES_U128);
    let hashes: Vec<u8> = HASHES_U128
        .iter()
        .flat_map(|hash| hash.to_le_bytes())
        .collect();
    let args = ArchiveBuilderArgsU128 {
        get_chunks_cb: chunks_missing::<u8>,
        ..unbuilt_builder_args_u128(&input, &hashes)
    };
    let mut builder = ptr::null_mut();
    // SAFETY: `args` points into `input` and `hashes`, which outlive the
    // builder, and `builder` is a local.
    assert_ok(unsafe {
        archive_builder_new_u128(&raw const args, &raw mut builder)
    });
    let mut comp = ptr::null_mut();
    // SAFETY: `builder` came from `archive_builder_new_u128` and hasn't been
    // built or freed; building consumes it. `comp` is a local.
    let status = unsafe { archive_builder_build_u128(builder, &raw mut comp) };
    assert_eq!(status_code(status), error, "u128");
    assert!(comp.is_null());
}

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn the_optimize_dictionary_setter_changes_the_build_like_the_rust_api() {
    let files = round_trip_files();

    let archive = ffi_round_trip_archive::<u64>(&files, |builder| {
        // SAFETY: `builder` is the live builder the round trip passes in.
        assert_ok(unsafe {
            archive_builder_set_optimize_dictionary_u64(builder, true)
        });
    });

    assert_bytes_eq(
        &archive,
        &rust_round_trip_archive::<u64>(&files, true),
        "archive built with an optimized dictionary",
    );
}

/// `(progress type, total chunks)` for each progress report.
type ProgressLog = Mutex<Vec<(i32, u64)>>;

extern "C" fn record_progress(progress: FFIProgress, user_data: *mut c_void) {
    // SAFETY: the test below passes a `ProgressLog` that outlives the build.
    let log = unsafe { &*user_data.cast::<ProgressLog>() };
    log.lock().unwrap().push((progress.ty as i32, progress.total_chunks));
}

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn the_progress_callback_reports_each_stage_of_a_build() {
    let log: ProgressLog = Mutex::new(Vec::new());

    ffi_round_trip_archive::<u64>(&round_trip_files(), |builder| {
        // SAFETY: `builder` is the live builder the round trip passes in,
        // and `log` outlives the build.
        assert_ok(unsafe {
            archive_builder_set_c_progress_u64(
                builder,
                record_progress,
                ptr::from_ref(&log).cast_mut().cast(),
            )
        });
    });

    let log = log.into_inner().unwrap();
    let stage = |ty: FFIProgressType| ty as i32;
    let of = |wanted: i32| log.iter().filter(|(ty, _)| *ty == wanted).count();
    let compressing = log.iter()
        .find(|(ty, _)| *ty == stage(FFIProgressType::Compressing))
        .expect("a Compressing report");

    assert_eq!(log[0].0, stage(FFIProgressType::GeneratingDictionary));
    assert_eq!(log[1].0, stage(FFIProgressType::DictionaryDone));
    assert_eq!(log[2], *compressing);
    assert!(compressing.1 > 0);
    assert_eq!(
        of(stage(FFIProgressType::ChunkCompressed)) as u64,
        compressing.1
    );
    assert_eq!(log[log.len() - 1].0, stage(FFIProgressType::Finalizing));
}

// Null arguments
//
// A case table builds each struct with `Args { field: ptr::null(), ..args }`.
// The struct isn't `Copy`, but `..args` only reads the remaining fields, and
// those are all `Copy` pointers, so `args` stays usable for the next row.

/// A null `chunk_metadata` is rejected at both of these lengths. A slice
/// can't be built from a null pointer even for a length of 0.
const NULL_METADATA_LENGTHS: [usize; 2] = [0, 3];

fn manifest_without_metadata<F>(len: usize) -> FFIFileManifestParent<F> {
    FFIFileManifestParent {
        chunk_metadata: ptr::null(),
        chunk_metadata_len: len,
        chunk_metadata_cap: len,
    }
}

fn assert_null_argument(what: &str, status: SsStatus) {
    assert_eq!(
        status_code(status),
        status_code(SsStatus::NullArgument),
        "null {what}"
    );
}

/// Checks an export taking only an arguments struct: a null struct, then
/// each row of `cases`, which has one field set to null.
fn assert_args_rejected<A>(
    export: unsafe extern "C" fn(*const A) -> SsStatus,
    cases: &[(&str, A)],
) {
    // SAFETY: the export checks the struct pointer before reading it.
    assert_null_argument("args", unsafe { export(ptr::null()) });

    for (what, args) in cases {
        // SAFETY: `args` is live for the call, and the export returns at its
        // null field without reading through any null pointer.
        assert_null_argument(what, unsafe { export(ptr::from_ref(args)) });
    }
}

/// Checks an export taking an arguments struct and an out-pointer: each of
/// those null, then each row of `cases`, which has one field set to null.
fn assert_args_and_out_rejected<A, O>(
    export: unsafe extern "C" fn(*const A, *mut O) -> SsStatus,
    valid: &A,
    cases: &[(&str, A)],
) {
    // Uninitialized is enough: every call here has to return before writing
    // to it, and it's never read.
    let mut out_slot = MaybeUninit::<O>::uninit();
    let out = out_slot.as_mut_ptr();

    // SAFETY: the export checks the struct pointer before reading it, and
    // `out` is a local that it doesn't reach.
    assert_null_argument("args", unsafe { export(ptr::null(), out) });
    // SAFETY: `valid` is live for the call, and the export checks the
    // out-pointer before using anything in it.
    assert_null_argument("out_ptr", unsafe {
        export(ptr::from_ref(valid), ptr::null_mut())
    });

    for (what, args) in cases {
        // SAFETY: `args` is live for the call, and the export returns at its
        // null field without writing to `out`.
        assert_null_argument(what, unsafe { export(ptr::from_ref(args), out) });
    }
}

/// Checks a builder setter with a null handle.
fn assert_setter_rejects_null<B, V>(
    what: &str,
    set: unsafe extern "C" fn(*mut B, V) -> SsStatus,
    value: V,
) {
    // SAFETY: the setter checks the handle before using it.
    assert_null_argument(what, unsafe { set(ptr::null_mut(), value) });
}

#[test]
fn create_file_manifest_and_chunks_rejects_each_null_pointer() {
    let name = c"file.bin";
    let data = [0_u8; 4];
    // Never read: every call here returns before looking at the chunks.
    let args = CreateFileManifestAndChunksArgs {
        file_name_ptr: name.as_ptr(),
        file_data_array_ptr: data.as_ptr(),
        file_data_len: data.len(),
        chunks_array_ptr: ptr::dangling(),
        chunks_len: 0,
    };
    let cases = [
        (
            "file name",
            CreateFileManifestAndChunksArgs {
                file_name_ptr: ptr::null(),
                ..args
            },
        ),
        (
            "file data",
            CreateFileManifestAndChunksArgs {
                file_data_array_ptr: ptr::null(),
                ..args
            },
        ),
        (
            "chunks",
            CreateFileManifestAndChunksArgs {
                chunks_array_ptr: ptr::null(),
                ..args
            },
        ),
    ];

    assert_args_and_out_rejected(
        create_file_manifest_and_chunks_u64,
        &args,
        &cases,
    );
    assert_args_and_out_rejected(
        create_file_manifest_and_chunks_u128,
        &args,
        &cases,
    );
}

#[test]
fn process_file_in_memory_rejects_each_null_pointer() {
    let name = c"file.bin";
    let data = [0_u8; 4];
    let file = FFIFileData {
        filename: name.as_ptr(),
        file_data: data.as_ptr(),
        file_data_len: data.len(),
    };
    let mut out_slot = ptr::null_mut();
    let out = &raw mut out_slot;

    let calls = [
        ("filename", FFIFileData { filename: ptr::null(), ..file }, out),
        ("file data", FFIFileData { file_data: ptr::null(), ..file }, out),
        ("out_ptr", FFIFileData { ..file }, ptr::null_mut()),
    ];
    for (what, file, out) in calls {
        // SAFETY: one pointer is null, which the function checks before
        // reading anything; the others point into live locals.
        let status =
            unsafe { process_file_in_memory_ffi(file, WINDOW_SIZE, out) };
        assert_null_argument(what, status);
    }
    assert!(out_slot.is_null());
}

#[test]
fn verify_single_file_u64_rejects_each_null_pointer() {
    let input = host_input::<u64, u64>(HASHES_U64);
    let host = VerifyHost::new(HASHES_U64);
    let (_, veri_hash) = file_and_hash(0);
    let args = VerifySingleFileArgsU64 {
        filename: input.name_ptrs[0],
        file_manifest_parent: &raw const input.manifests[0],
        veri_hash_array_ptr: veri_hash.as_ptr(),
        user_data: ptr::from_ref(&host).cast_mut().cast(),
        get_chunks_cb: LEND_U64,
        free_chunks_cb: take_back_chunks::<VerifyHost<u64>>,
        progress_cb: verify_progress::<u64>,
    };
    let no_metadata = NULL_METADATA_LENGTHS.map(manifest_without_metadata);

    assert_args_rejected(
        verify_single_file_u64,
        &[
            ("filename", VerifySingleFileArgsU64 {
                filename: ptr::null(),
                ..args
            }),
            ("manifest", VerifySingleFileArgsU64 {
                file_manifest_parent: ptr::null(),
                ..args
            }),
            ("hash", VerifySingleFileArgsU64 {
                veri_hash_array_ptr: ptr::null(),
                ..args
            }),
            ("chunk metadata, empty", VerifySingleFileArgsU64 {
                file_manifest_parent: &raw const no_metadata[0],
                ..args
            }),
            ("chunk metadata", VerifySingleFileArgsU64 {
                file_manifest_parent: &raw const no_metadata[1],
                ..args
            }),
        ],
    );
    assert_eq!(host.progress.load(Ordering::Relaxed), 0);
}

#[test]
fn verify_single_file_u128_rejects_each_null_pointer() {
    let input = host_input::<u128, U128Bytes>(HASHES_U128);
    let host = VerifyHost::new(HASHES_U128);
    let (_, veri_hash) = file_and_hash(0);
    let args = VerifySingleFileArgsU128 {
        filename: input.name_ptrs[0],
        file_manifest_parent: &raw const input.manifests[0],
        veri_hash_array_ptr: veri_hash.as_ptr(),
        user_data: ptr::from_ref(&host).cast_mut().cast(),
        get_chunks_cb: LEND_U128,
        free_chunks_cb: take_back_chunks::<VerifyHost<u128>>,
        progress_cb: verify_progress::<u128>,
    };
    let no_metadata = NULL_METADATA_LENGTHS.map(manifest_without_metadata);

    assert_args_rejected(
        verify_single_file_u128,
        &[
            ("filename", VerifySingleFileArgsU128 {
                filename: ptr::null(),
                ..args
            }),
            ("manifest", VerifySingleFileArgsU128 {
                file_manifest_parent: ptr::null(),
                ..args
            }),
            ("hash", VerifySingleFileArgsU128 {
                veri_hash_array_ptr: ptr::null(),
                ..args
            }),
            ("chunk metadata, empty", VerifySingleFileArgsU128 {
                file_manifest_parent: &raw const no_metadata[0],
                ..args
            }),
            ("chunk metadata", VerifySingleFileArgsU128 {
                file_manifest_parent: &raw const no_metadata[1],
                ..args
            }),
        ],
    );
    assert_eq!(host.progress.load(Ordering::Relaxed), 0);
}

#[test]
fn test_compression_rejects_each_null_pointer() {
    let hashes = HASHES_U64;
    let args = TestCompressionArgsU64 {
        total_data_size: 12,
        sorted_hashes_array_ptr: hashes.as_ptr(),
        sorted_hashes_len: hashes.len(),
        worker_count: WORKER_COUNT,
        dictionary_size: 1024,
        compression_level: COMPRESSION_LEVEL,
        user_data: ptr::null_mut(),
        get_chunks_cb: chunks_fail::<u64>,
        free_chunks_cb: free_nothing,
    };
    assert_args_and_out_rejected(
        test_compression_u64,
        &args,
        &[("hashes", TestCompressionArgsU64 {
            sorted_hashes_array_ptr: ptr::null(),
            ..args
        })],
    );

    let hash_bytes = [0_u8; 16];
    let args = TestCompressionArgsU128 {
        total_data_size: 12,
        sorted_hashes_array_ptr: hash_bytes.as_ptr(),
        sorted_hashes_len: 1,
        worker_count: WORKER_COUNT,
        dictionary_size: 1024,
        compression_level: COMPRESSION_LEVEL,
        user_data: ptr::null_mut(),
        get_chunks_cb: chunks_fail::<u8>,
        free_chunks_cb: free_nothing,
    };
    assert_args_and_out_rejected(
        test_compression_u128,
        &args,
        &[("hashes", TestCompressionArgsU128 {
            sorted_hashes_array_ptr: ptr::null(),
            ..args
        })],
    );
}

#[test]
fn serialize_rejects_each_null_pointer() {
    let input = host_input::<u64, u64>(HASHES_U64);
    let args = SerializeUncompressedDataArgsU64 {
        manifest_array_ptr: input.manifests.as_ptr(),
        filenames: input.name_ptrs.as_ptr(),
        manifest_len: input.manifests.len(),
    };
    assert_args_and_out_rejected(
        serialize_uncompressed_data_u64,
        &args,
        &[
            ("manifests", SerializeUncompressedDataArgsU64 {
                manifest_array_ptr: ptr::null(),
                ..args
            }),
            ("filenames", SerializeUncompressedDataArgsU64 {
                filenames: ptr::null(),
                ..args
            }),
        ],
    );

    let input = host_input::<u128, U128Bytes>(HASHES_U128);
    let args = SerializeUncompressedDataArgsU128 {
        manifest_array_ptr: input.manifests.as_ptr(),
        filenames: input.name_ptrs.as_ptr(),
        manifest_len: input.manifests.len(),
    };
    assert_args_and_out_rejected(
        serialize_uncompressed_data_u128,
        &args,
        &[
            ("manifests", SerializeUncompressedDataArgsU128 {
                manifest_array_ptr: ptr::null(),
                ..args
            }),
            ("filenames", SerializeUncompressedDataArgsU128 {
                filenames: ptr::null(),
                ..args
            }),
        ],
    );
}

#[test]
fn serialize_rejects_null_chunk_metadata() {
    for len in NULL_METADATA_LENGTHS {
        let mut input = host_input::<u64, u64>(HASHES_U64);
        input.manifests[1] = manifest_without_metadata(len);
        let (status, out) = ffi_serialize_u64(&input, |_| {});
        assert_null_argument("chunk metadata", status);
        assert!(out.is_null());

        let mut input = host_input::<u128, U128Bytes>(HASHES_U128);
        input.manifests[1] = manifest_without_metadata(len);
        let (status, out) = ffi_serialize_u128(&input, |_| {});
        assert_null_argument("chunk metadata", status);
        assert!(out.is_null());
    }
}

#[test]
fn build_ssmc_prefix_rejects_null_chunk_metadata() {
    for len in NULL_METADATA_LENGTHS {
        let mut input = host_input::<u64, u64>(HASHES_U64);
        input.manifests[1] = manifest_without_metadata(len);
        let (status, out) =
            ffi_build_prefix(build_ssmc_prefix_u64, &input, |_, _| {});
        assert_null_argument("chunk metadata", status);
        assert!(out.is_null());

        let mut input = host_input::<u128, U128Bytes>(HASHES_U128);
        input.manifests[1] = manifest_without_metadata(len);
        let (status, out) =
            ffi_build_prefix(build_ssmc_prefix_u128, &input, |_, _| {});
        assert_null_argument("chunk metadata", status);
        assert!(out.is_null());
    }
}

#[test]
fn archive_builder_new_rejects_each_null_pointer() {
    let input = host_input::<u64, u64>(HASHES_U64);
    let args = unbuilt_builder_args_u64(&input, &HASHES_U64);
    assert_args_and_out_rejected(
        archive_builder_new_u64,
        &args,
        &[
            ("manifests", ArchiveBuilderArgsU64 {
                manifest_array_ptr: ptr::null(),
                ..args
            }),
            ("hashes", ArchiveBuilderArgsU64 {
                sorted_hashes_array_ptr: ptr::null(),
                ..args
            }),
        ],
    );

    let input = host_input::<u128, U128Bytes>(HASHES_U128);
    let hash_bytes = [0_u8; 16];
    let args = unbuilt_builder_args_u128(&input, &hash_bytes);
    assert_args_and_out_rejected(
        archive_builder_new_u128,
        &args,
        &[
            ("manifests", ArchiveBuilderArgsU128 {
                manifest_array_ptr: ptr::null(),
                ..args
            }),
            ("hashes", ArchiveBuilderArgsU128 {
                sorted_hashes_array_ptr: ptr::null(),
                ..args
            }),
        ],
    );
}

#[test]
fn archive_builder_setters_reject_a_null_handle() {
    assert_setter_rejects_null(
        "level",
        archive_builder_set_compression_level_u64,
        3,
    );
    assert_setter_rejects_null(
        "level",
        archive_builder_set_compression_level_u128,
        3,
    );
    assert_setter_rejects_null(
        "dictionary size",
        archive_builder_set_dictionary_size_u64,
        1024,
    );
    assert_setter_rejects_null(
        "dictionary size",
        archive_builder_set_dictionary_size_u128,
        1024,
    );
    assert_setter_rejects_null(
        "workers",
        archive_builder_set_worker_count_u64,
        2,
    );
    assert_setter_rejects_null(
        "workers",
        archive_builder_set_worker_count_u128,
        2,
    );
    assert_setter_rejects_null(
        "optimize",
        archive_builder_set_optimize_dictionary_u64,
        true,
    );
    assert_setter_rejects_null(
        "optimize",
        archive_builder_set_optimize_dictionary_u128,
        true,
    );

    // SAFETY: the setter checks the handle before storing the callback.
    let status = unsafe {
        archive_builder_set_c_progress_u64(
            ptr::null_mut(),
            ignore_progress,
            ptr::null_mut(),
        )
    };
    assert_null_argument("progress", status);
    // SAFETY: the setter checks the handle before storing the callback.
    let status = unsafe {
        archive_builder_set_c_progress_u128(
            ptr::null_mut(),
            ignore_progress,
            ptr::null_mut(),
        )
    };
    assert_null_argument("progress", status);
}

#[test]
fn archive_builder_build_rejects_each_null_pointer_and_keeps_the_builder() {
    let input = host_input::<u64, u64>(HASHES_U64);
    let args = unbuilt_builder_args_u64(&input, &HASHES_U64);
    let mut builder: *mut ArchiveBuilderU64 = ptr::null_mut();
    // SAFETY: `args` points into `input`, which outlives the builder, and
    // `builder` is a local.
    assert_ok(unsafe {
        archive_builder_new_u64(&raw const args, &raw mut builder)
    });
    let mut out = ptr::null_mut();
    // SAFETY: the null handle is checked before anything else, and `out` is
    // a local.
    let status = unsafe {
        archive_builder_build_u64(ptr::null_mut(), &raw mut out)
    };
    assert_null_argument("handle", status);
    // SAFETY: `builder` is live, and the null out-pointer is checked before
    // the handle is consumed.
    let status = unsafe { archive_builder_build_u64(builder, ptr::null_mut()) };
    assert_null_argument("out_ptr", status);
    // SAFETY: the rejected build didn't consume `builder`, so it's freed
    // once, here. Miri reports a double free if the build did consume it.
    unsafe { archive_builder_free_u64(builder) };

    let input = host_input::<u128, U128Bytes>(HASHES_U128);
    let hash_bytes = [0_u8; 16];
    let args = unbuilt_builder_args_u128(&input, &hash_bytes);
    let mut builder: *mut ArchiveBuilderU128 = ptr::null_mut();
    // SAFETY: `args` points into `input` and `hash_bytes`, which outlive the
    // builder, and `builder` is a local.
    assert_ok(unsafe {
        archive_builder_new_u128(&raw const args, &raw mut builder)
    });
    // SAFETY: the null handle is checked before anything else, and `out` is
    // a local.
    let status = unsafe {
        archive_builder_build_u128(ptr::null_mut(), &raw mut out)
    };
    assert_null_argument("handle", status);
    // SAFETY: `builder` is live, and the null out-pointer is checked before
    // the handle is consumed.
    let status = unsafe { archive_builder_build_u128(builder, ptr::null_mut()) };
    assert_null_argument("out_ptr", status);
    // SAFETY: the rejected build didn't consume `builder`, so it's freed
    // once, here. Miri reports a double free if the build did consume it.
    unsafe { archive_builder_free_u128(builder) };
    assert!(out.is_null());
}

/// A host may pass on whatever a failed call left behind, which is null, so
/// every exported free function must accept null.
#[test]
fn every_free_accepts_null() {
    // SAFETY: `free_ssmc_prefix` returns early on null.
    unsafe { free_ssmc_prefix(ptr::null_mut()) };
    // SAFETY: `free_serialized_output_u64` returns early on null.
    unsafe { free_serialized_output_u64(ptr::null_mut()) };
    // SAFETY: `free_serialized_output_u128` returns early on null.
    unsafe { free_serialized_output_u128(ptr::null_mut()) };
    // SAFETY: `archive_builder_free_u64` ignores a null pointer.
    unsafe { archive_builder_free_u64(ptr::null_mut()) };
    // SAFETY: `archive_builder_free_u128` ignores a null pointer.
    unsafe { archive_builder_free_u128(ptr::null_mut()) };
    // SAFETY: `free_file_manifest_and_chunks_u64` returns early on null.
    unsafe { free_file_manifest_and_chunks_u64(ptr::null_mut()) };
    // SAFETY: `free_file_manifest_and_chunks_u128` returns early on null.
    unsafe { free_file_manifest_and_chunks_u128(ptr::null_mut()) };
    // SAFETY: `free_processed_file_data_ffi` returns early on null.
    unsafe { free_processed_file_data_ffi(ptr::null_mut()) };
    // SAFETY: `archive_data_free` returns early on null.
    unsafe { archive_data_free(ptr::null_mut()) };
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
    let bytes = usize::try_from(offset).ok()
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
            ssmc_archive_open_memory(bytes.as_ptr(), bytes.len(), &raw mut archive)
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

    fn from(status: SsStatus, archive: *mut SsmcArchive) -> Result<Self, SsStatus> {
        match status {
            SsStatus::Ok => Ok(Self { archive, _source: PhantomData }),
            status => Err(status),
        }
    }

    fn file_count(&self) -> usize {
        let mut count = 0;
        // SAFETY: the archive is open and `count` is a local.
        let status = unsafe { ssmc_archive_file_count(self.archive, &raw mut count) };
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
    fn write_responding(&self, file: usize, respond: i32) -> Result<Vec<u8>, SsStatus> {
        let mut sink = Sink { data: Vec::new(), respond };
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
        match unsafe { ssmc_file_reader_open(self.archive, file, &raw mut reader) } {
            SsStatus::Ok => Ok(FileReader { reader, _archive: PhantomData }),
            status => Err(status),
        }
    }
}

/// What a write callback collects, and what it answers.
struct Sink {
    data: Vec<u8>,
    respond: i32,
}

unsafe extern "C" fn collect(user_data: *mut c_void, data: *const u8, length: usize) -> i32 {
    // SAFETY: these tests pass a `Sink`, used by nothing else during the
    // call.
    let sink = unsafe { &mut *user_data.cast::<Sink>() };
    assert!(!data.is_null());
    // SAFETY: the library passes `length` readable bytes.
    sink.data.extend_from_slice(unsafe { slice::from_raw_parts(data, length) });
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
    fn read(&mut self, offset: u64, length: usize) -> Result<Vec<u8>, SsStatus> {
        let mut buffer = Vec::with_capacity(length);
        // SAFETY: the reader is open and used by this thread only, and
        // `buffer` has room for `length` bytes, which nothing else uses.
        let status = unsafe {
            ssmc_file_reader_read(self.reader, offset, length, buffer.as_mut_ptr())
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
            let opened = Opened::open(how, &host).unwrap_or_else(|status| panic!("{how:?}: {status:?}"));
            assert_eq!(opened.file_count(), 3, "{how:?}");
            let files: Vec<(String, u64)> = (0..3)
                .map(|file| (opened.name(file).unwrap(), opened.size(file).unwrap()))
                .collect();
            assert_eq!(
                files,
                [("a.bin".to_owned(), 9), ("b.bin".to_owned(), 7), ("c.bin".to_owned(), 0)],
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
            assert_eq!(opened.write_responding(2, fail), Ok(Vec::new()), "{how:?}");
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
        assert!(matches!(Opened::open(how, &cut), Err(status) if status == expected), "{how:?}");
    }

    let mut not_ssmc = bytes.clone();
    not_ssmc[..8].copy_from_slice(b"NOTSSMC!");
    let mut no_such_hash = rust_archive([1_u64, 2, 3], HASH_TYPE_XXH3_64);
    no_such_hash[offset_of!(FileHeader, hash_type)] = 0xEE;
    // A reader would allocate a chunk's stored length before reading it.
    let stored_too_long = rust_archive_stored_as([1_u64, 2, 3], HASH_TYPE_XXH3_64, u32::MAX);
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
            assert_eq!(opened.reader(0).unwrap().read(0, 1), Err(SsStatus::DamagedData), "{how:?}");
            // A write loads the dictionary into zstd, which is C, before it
            // reads anything.
            if !cfg!(miri) {
                assert_eq!(opened.write(0), Err(SsStatus::DamagedData), "{how:?}");
            }
        }
    }
}

#[test]
fn opening_through_a_reader_reads_only_the_metadata() {
    let [mut bytes, _] = listed_archives();
    let metadata_end = prefix_len(&bytes);
    // A data offset far past the metadata, as damage could leave it.
    let header = parse_file_header(&bytes[..FileHeader::HEADER_SIZE as usize]).unwrap();
    let at = header.format_data_offset as usize + offset_of!(SSMCFormatData, data_offset);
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
        let host = ArchiveBytes { fail_at: Some((opening, respond)), ..ArchiveBytes::new(bytes.clone()) };
        let opened = Opened::from_reader(&host).unwrap();
        assert_eq!(opened.reader(0).unwrap().read(0, 1), Err(expected), "{respond}");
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
        unsafe { ssmc_archive_open_memory(ptr::null(), 0, &raw mut out_archive) },
        // SAFETY: a null `out_archive`; `bytes` is live.
        unsafe { ssmc_archive_open_memory(bytes.as_ptr(), bytes.len(), ptr::null_mut()) },
        // SAFETY: a null `read`; `out_archive` is a local.
        unsafe { ssmc_archive_open_reader(None, ptr::null_mut(), 0, &raw mut out_archive) },
        // SAFETY: a null `out_archive`, refused before `read` is called.
        unsafe { ssmc_archive_open_reader(Some(read_archive), ptr::null_mut(), 0, ptr::null_mut()) },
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
        unsafe { ssmc_file_write(ptr::null(), 0, Some(collect), ptr::null_mut(), 1) },
        // SAFETY: a null `write`; the archive is open.
        unsafe { ssmc_file_write(opened.archive, 0, None, ptr::null_mut(), 1) },
        // SAFETY: a null archive; `out_reader` is a local.
        unsafe { ssmc_file_reader_open(ptr::null(), 0, &raw mut out_reader) },
        // SAFETY: a null `out_reader`; the archive is open.
        unsafe { ssmc_file_reader_open(opened.archive, 0, ptr::null_mut()) },
        // SAFETY: a null reader; `byte` is a local.
        unsafe { ssmc_file_reader_read(ptr::null_mut(), 0, 1, byte.as_mut_ptr()) },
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
    let archive = ffi_round_trip_archive::<u64>(&files, |_| {});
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
        assert_eq!(opened.write_responding(0, respond), Err(expected), "write {respond}");

        let host = ArchiveBytes { fail_at: Some((opening, respond)), ..ArchiveBytes::new(archive.clone()) };
        let opened = Opened::from_reader(&host).unwrap();
        assert_eq!(opened.write(0), Err(expected), "read {respond}");
    }
}
