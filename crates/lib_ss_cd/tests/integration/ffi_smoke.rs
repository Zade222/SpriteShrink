//! Calls the C exports directly from Rust, the way a C host would.
//!
//! The archive is built here from audio sectors only: writing or reading it
//! back decodes FLAC, which is Rust, and never zstd, which is C, so these
//! tests run under Miri too. Only the test that reads data chunks is
//! skipped there.
//!
//! The audio is stored already encoded, in `tests/fixtures`: under Miri,
//! encoding it took about as long as the rest of a test, and nextest runs
//! each test in its own process, so it would be encoded once per test.

use std::{
    ffi::{CStr, c_char, c_void},
    marker::PhantomData,
    ptr,
    sync::{
        Mutex,
        atomic::{AtomicI32, AtomicUsize, Ordering},
    },
};

use bitcode::Encode;
use sprite_shrink::{
    HASH_TYPE_XXH3_64, HASH_TYPE_XXH3_128,
    ChunkLocation, CompressionResult, Hashable,
};
use sprite_shrink_cd::{
    NO_COLLECTION,
    ContentBlock, DiscArea, DiscFile, DiscIndex, DiscManifest, DiscTrack,
    RleSectorMap, SSMDPrefix, SSMDTocEntry, SectorType, TrackSession,
    TrackType,
    build_ssmd_prefix, compress_audio_block, decompress_flac_block,
    generate_cue_string,
    generate_split_cue_string,
    ffi::{
        SsmdArchive, SsCallbackStatus, SsmdDiscReader, SsStatus,
        ssmd_archive_disc_count, ssmd_archive_free, ssmd_archive_open_memory,
        ssmd_archive_open_reader, ssmd_disc_collection, ssmd_disc_cue_sheet,
        ssmd_disc_file_count, ssmd_disc_file_name, ssmd_disc_file_size,
        ssmd_disc_keeps_layout, ssmd_disc_name, ssmd_disc_reader_free,
        ssmd_disc_reader_open, ssmd_disc_reader_read, ssmd_disc_size,
        ssmd_disc_write, ssmd_string_free,
    },
};
use xxhash_rust::xxh3::xxh3_64;

const SECTOR: usize = 2352;
const DISC_SECTORS: usize = 5;

/// The discs in the test archive, by index.
const PLAIN: usize = 0;
const GDROM: usize = 1;
const OLD: usize = 2;
const CLASH: usize = 3;
const FOLDER: usize = 4;

/// Five sectors of audio that don't repeat.
fn image() -> Vec<u8> {
    (0..DISC_SECTORS * SECTOR)
        .map(|i| u8::try_from((i * 7 + i / 251) % 256).unwrap())
        .collect()
}

fn track(number: u8, area: DiscArea) -> DiscTrack {
    DiscTrack {
        number,
        track_type: TrackType::Audio,
        indices: vec![DiscIndex { number: 1, sector: 0 }],
        pregap: 0,
        postgap: 0,
        area,
        session: TrackSession::default(),
    }
}

/// Files of 3, 0 and 2 sectors, the empty one without tracks.
fn three_files(names: [&str; 3], second_area: DiscArea) -> Vec<DiscFile> {
    vec![
        DiscFile {
            name: names[0].to_string(),
            sector_count: 3,
            tracks: vec![track(1, DiscArea::SingleDensity)],
        },
        DiscFile { name: names[1].to_string(), sector_count: 0, tracks: Vec::new() },
        DiscFile {
            name: names[2].to_string(),
            sector_count: 2,
            tracks: vec![track(2, second_area)],
        },
    ]
}

fn manifest<H: Copy>(files: Vec<DiscFile>, hash: H, image: &[u8]) -> DiscManifest<H> {
    DiscManifest {
        files,
        lba_map: vec![(0, 150)],
        rle_sector_map: RleSectorMap {
            runs: vec![(u32::try_from(DISC_SECTORS).unwrap(), SectorType::Audio)],
        },
        audio_block_map: vec![ContentBlock {
            start_sector: 0,
            sector_count: u32::try_from(DISC_SECTORS).unwrap(),
            content_hash: hash,
            sector_type: SectorType::Audio,
        }],
        data_stream_layout: Vec::new(),
        subheader_index: Vec::new(),
        disc_exception_index: Vec::new(),
        integrity_hash: xxh3_64(image),
    }
}

/// The test archive's discs, all holding `image()`:
/// - `PLAIN`, a CD in three files, the second empty;
/// - `GDROM`, the same with a high-density track;
/// - `OLD`, with no file layout, as before format 2.1;
/// - `CLASH`, whose file names differ only in case;
/// - `FOLDER`, with a file name that has a folder in it.
struct TestArchive<H> {
    bytes: Vec<u8>,
    /// The length of the metadata before the audio.
    prefix_len: usize,
    manifests: Vec<DiscManifest<H>>,
}

fn build<H: Hashable + Encode>(hash_type: u8) -> TestArchive<H> {
    build_with(hash_type, |_, _| {})
}

/// The test archive, with its table of contents and manifests changed by
/// `edit` before they're written.
fn build_with<H: Hashable + Encode>(
    hash_type: u8,
    edit: impl FnOnce(&mut Vec<SSMDTocEntry>, &mut Vec<DiscManifest<H>>),
) -> TestArchive<H> {
    let image = image();
    let hash = H::from_bytes_with_seed(&image);
    let flac = AUDIO_BLOCK;
    let flac_len = u32::try_from(flac.len()).unwrap();

    let names = ["plain.bin", "gdrom.bin", "old.bin", "clash.bin", "folder.bin"];
    let collections = [0, 0, NO_COLLECTION, 1, 2];
    let mut toc: Vec<SSMDTocEntry> = names.iter().zip(collections)
        .map(|(name, collection_id)| SSMDTocEntry {
            filename: (*name).to_string(),
            collection_id,
            uncompressed_size: image.len() as u64,
        })
        .collect();
    let mut manifests = vec![
        manifest(three_files(["a.bin", "empty.bin", "b.bin"], DiscArea::SingleDensity), hash, &image),
        manifest(three_files(["g1.bin", "g0.bin", "g2.bin"], DiscArea::HighDensity), hash, &image),
        manifest(Vec::new(), hash, &image),
        manifest(three_files(["Track.bin", "empty.bin", "track.BIN"], DiscArea::SingleDensity), hash, &image),
        manifest(three_files(["a.bin", "empty.bin", "sub/b.bin"], DiscArea::SingleDensity), hash, &image),
    ];
    edit(&mut toc, &mut manifests);

    let comp = CompressionResult {
        dictionary: Vec::new(),
        dictionary_size: 0,
        enc_chunk_index: Vec::new(),
        enc_chunk_index_size: 0,
    };
    let audio_block_index = [(hash, ChunkLocation { offset: 0, compressed_length: flac_len })];
    let mut bytes = build_ssmd_prefix(&SSMDPrefix {
        toc: &toc,
        disc_manifests: &manifests,
        comp: &comp,
        audio_block_index: &audio_block_index,
        exception_index: &[],
        subheader_table: &[],
        exception_blob: &[],
        audio_blob_size: flac.len() as u64,
        hash_type,
    })
    .unwrap();
    let prefix_len = bytes.len();
    bytes.extend_from_slice(flac);

    TestArchive { bytes, prefix_len, manifests }
}

/// `image()` as `compress_audio_block` encoded it.
/// [`the_stored_audio_block_holds_the_image`] checks it.
const AUDIO_BLOCK: &[u8] = include_bytes!("../fixtures/ffi_audio_block.flac");

/// The stored block decodes to `image()`, and the encoder still makes a
/// block that does. Its bytes may differ from the stored one's after a
/// flac-codec update, which doesn't matter to these tests.
#[test]
fn the_stored_audio_block_holds_the_image() {
    let image = image();
    assert_eq!(decompress_flac_block(AUDIO_BLOCK, image.len()).unwrap(), image);
    let encoded = compress_audio_block(&image, false).unwrap();
    assert_eq!(decompress_flac_block(&encoded, image.len()).unwrap(), image);
}

/// The host side of a read callback: the archive's bytes, and the status
/// to return from read number `fail_at` (from 0) on.
struct Reader {
    bytes: Vec<u8>,
    reads: AtomicUsize,
    fail_at: usize,
    fail_with: AtomicI32,
}

impl Reader {
    fn new(bytes: Vec<u8>) -> Self {
        Self::failing(bytes, usize::MAX, 0)
    }

    fn failing(bytes: Vec<u8>, fail_at: usize, status: i32) -> Self {
        Self {
            bytes,
            reads: AtomicUsize::new(0),
            fail_at,
            fail_with: AtomicI32::new(status),
        }
    }

    fn user_data(&self) -> *mut c_void {
        ptr::from_ref(self).cast_mut().cast()
    }
}

/// Copies from a `Reader`. It only uses atomics, so it's thread-safe.
unsafe extern "C" fn read_bytes(
    user_data: *mut c_void,
    offset: u64,
    buffer: *mut u8,
    length: usize,
) -> i32 {
    // SAFETY: these tests pass a `Reader` that outlives the archive.
    let reader = unsafe { &*user_data.cast::<Reader>() };
    if reader.reads.fetch_add(1, Ordering::Relaxed) >= reader.fail_at {
        return reader.fail_with.load(Ordering::Relaxed);
    }
    let start = usize::try_from(offset).unwrap();
    let Some(bytes) = reader.bytes.get(start..start + length) else {
        return SsCallbackStatus::Error as i32;
    };
    // SAFETY: the library passes `length` writable bytes.
    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, length) };
    SsCallbackStatus::Ok as i32
}

/// How a test archive is opened.
#[derive(Clone, Copy, Debug)]
enum Open {
    Memory,
    Reader,
}

/// An open archive and what it borrows, freed on drop.
struct Opened<'a> {
    archive: *mut SsmdArchive,
    _bytes: &'a [u8],
}

impl Drop for Opened<'_> {
    fn drop(&mut self) {
        // SAFETY: `archive` came from an open function and is freed only
        // here.
        unsafe { ssmd_archive_free(self.archive) };
    }
}

fn open<'a>(how: Open, bytes: &'a [u8], reader: &'a Reader) -> Result<Opened<'a>, SsStatus> {
    let mut archive = ptr::null_mut();
    let status = match how {
        // SAFETY: `bytes` outlives the returned `Opened`, which frees the
        // archive, and isn't written meanwhile; `archive` is a local.
        Open::Memory => unsafe {
            ssmd_archive_open_memory(bytes.as_ptr(), bytes.len(), &raw mut archive)
        },
        // SAFETY: `reader` outlives the returned `Opened`, which frees the
        // archive; `read_bytes` uses only atomics and immutable bytes, so
        // it's thread-safe; `archive` is a local.
        Open::Reader => unsafe {
            ssmd_archive_open_reader(
                Some(read_bytes),
                reader.user_data(),
                reader.bytes.len() as u64,
                &raw mut archive,
            )
        },
    };
    match status {
        SsStatus::Ok => Ok(Opened { archive, _bytes: bytes }),
        status => Err(status),
    }
}

/// Calls an accessor that writes one value.
fn get<T: Default>(call: impl FnOnce(*mut T) -> SsStatus) -> Result<T, SsStatus> {
    let mut value = T::default();
    match call(&raw mut value) {
        SsStatus::Ok => Ok(value),
        status => Err(status),
    }
}

/// Calls an accessor that writes a borrowed string, valid while `archive`
/// is open.
fn get_str(
    _archive: &Opened,
    call: impl FnOnce(*mut *const c_char) -> SsStatus,
) -> Result<String, SsStatus> {
    let mut name = ptr::null();
    match call(&raw mut name) {
        // SAFETY: on success the library wrote a nul-terminated string
        // that lives as long as the archive, which `_archive` borrows.
        SsStatus::Ok => Ok(unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned()
        ),
        status => Err(status),
    }
}

/// The accessors, each called on an open archive with a local out-pointer.
impl Opened<'_> {
    fn disc_count(&self) -> Result<usize, SsStatus> {
        // SAFETY: the archive is open and `out` is a local from `get`.
        get(|out| unsafe { ssmd_archive_disc_count(self.archive, out) })
    }

    fn name(&self, disc: usize) -> Result<String, SsStatus> {
        // SAFETY: the archive is open and `out` is a local from `get_str`.
        get_str(self, |out| unsafe { ssmd_disc_name(self.archive, disc, out) })
    }

    fn size(&self, disc: usize) -> Result<u64, SsStatus> {
        // SAFETY: the archive is open and `out` is a local from `get`.
        get(|out| unsafe { ssmd_disc_size(self.archive, disc, out) })
    }

    fn collection(&self, disc: usize) -> Result<u8, SsStatus> {
        // SAFETY: the archive is open and `out` is a local from `get`.
        get(|out| unsafe { ssmd_disc_collection(self.archive, disc, out) })
    }

    fn keeps_layout(&self, disc: usize) -> Result<bool, SsStatus> {
        // SAFETY: the archive is open and `out` is a local from `get`.
        get(|out| unsafe { ssmd_disc_keeps_layout(self.archive, disc, out) })
    }

    fn file_count(&self, disc: usize) -> Result<usize, SsStatus> {
        // SAFETY: the archive is open and `out` is a local from `get`.
        get(|out| unsafe { ssmd_disc_file_count(self.archive, disc, out) })
    }

    fn file_name(&self, disc: usize, file: usize) -> Result<String, SsStatus> {
        // SAFETY: the archive is open and `out` is a local from `get_str`.
        get_str(self, |out| unsafe { ssmd_disc_file_name(self.archive, disc, file, out) })
    }

    fn file_size(&self, disc: usize, file: usize) -> Result<u64, SsStatus> {
        // SAFETY: the archive is open and `out` is a local from `get`.
        get(|out| unsafe { ssmd_disc_file_size(self.archive, disc, file, out) })
    }

    /// The CUE sheet, or `InternalError` if its length isn't the one
    /// reported.
    fn cue_sheet(&self, disc: usize, split: bool) -> Result<String, SsStatus> {
        let mut sheet = ptr::null_mut();
        let mut len = 0;
        // SAFETY: the archive is open, and both out-pointers are locals.
        let status = unsafe {
            ssmd_disc_cue_sheet(self.archive, disc, split, &raw mut sheet, &raw mut len)
        };
        if status != SsStatus::Ok {
            return Err(status);
        }
        // SAFETY: on success `sheet` is a nul-terminated string, the
        // caller's until freed below.
        let text = unsafe { CStr::from_ptr(sheet) }.to_string_lossy().into_owned();
        // SAFETY: `sheet` came from `ssmd_disc_cue_sheet` and isn't used
        // again.
        unsafe { ssmd_string_free(sheet) };
        if text.len() == len { Ok(text) } else { Err(SsStatus::InternalError) }
    }
}

/// A disc reader, freed on drop, which the borrow of its archive puts
/// before the archive's.
struct DiscReader<'a> {
    reader: *mut SsmdDiscReader,
    _archive: PhantomData<&'a SsmdArchive>,
}

impl Drop for DiscReader<'_> {
    fn drop(&mut self) {
        // SAFETY: `reader` came from `ssmd_disc_reader_open`, its archive
        // is still open (borrowed by `self`), and it's freed only here.
        unsafe { ssmd_disc_reader_free(self.reader) };
    }
}

impl DiscReader<'_> {
    /// `count` sectors from `first`, read into an uninitialized buffer, as
    /// one from C's `malloc` is.
    fn read(&mut self, first: u32, count: usize) -> Result<Vec<u8>, SsStatus> {
        let mut buffer = Vec::with_capacity(count * SECTOR);
        // SAFETY: the reader is open and used by this thread only, and
        // `buffer` has room for `count` sectors, which nothing else uses.
        let status = unsafe {
            ssmd_disc_reader_read(self.reader, first, count, buffer.as_mut_ptr())
        };
        match status {
            SsStatus::Ok => {
                // SAFETY: the read succeeded, so it wrote all `count`
                // sectors of the buffer's capacity.
                unsafe { buffer.set_len(count * SECTOR) };
                Ok(buffer)
            }
            status => Err(status),
        }
    }
}

impl Opened<'_> {
    fn disc_reader(&self, disc: usize) -> Result<DiscReader<'_>, SsStatus> {
        // SAFETY: the archive is open and outlives the `DiscReader`, which
        // borrows it; `out` is a local from `get`.
        get(|out| unsafe { ssmd_disc_reader_open(self.archive, disc, out) })
            .map(|reader| DiscReader { reader, _archive: PhantomData })
    }
}

/// The host side of a write callback: every call, and the status to
/// return from call number `fail_at` (from 0) on.
#[derive(Default)]
struct Writer {
    calls: Mutex<Vec<(usize, Vec<u8>)>>,
    fail_at: Option<(usize, i32)>,
}

unsafe extern "C" fn write_bytes(
    user_data: *mut c_void,
    file_index: usize,
    data: *const u8,
    length: usize,
) -> i32 {
    // SAFETY: these tests pass a `Writer` that outlives the call.
    let writer = unsafe { &*user_data.cast::<Writer>() };
    let mut calls = writer.calls.lock().unwrap();
    if let Some((at, status)) = writer.fail_at
        && calls.len() >= at
    {
        return status;
    }
    let bytes = if data.is_null() {
        assert_eq!(length, 0, "null data with a length");
        Vec::new()
    } else {
        // SAFETY: the library passes `length` readable bytes.
        unsafe { std::slice::from_raw_parts(data, length) }.to_vec()
    };
    calls.push((file_index, bytes));
    SsCallbackStatus::Ok as i32
}

fn write(archive: &Opened, disc: usize, split: bool, writer: &Writer) -> SsStatus {
    // SAFETY: the archive is open, and `writer` outlives the call.
    unsafe {
        ssmd_disc_write(
            archive.archive,
            disc,
            split,
            Some(write_bytes),
            ptr::from_ref(writer).cast_mut().cast(),
            2,
        )
    }
}

/// Each file's bytes from a writer's calls, checking the calls came in
/// file order and every file had at least one.
fn files_written(writer: Writer) -> Vec<Vec<u8>> {
    let mut files: Vec<Vec<u8>> = Vec::new();
    for (index, bytes) in writer.calls.into_inner().unwrap() {
        if index == files.len() {
            files.push(Vec::new());
        }
        assert_eq!(index + 1, files.len(), "file {index} out of order");
        files.last_mut().unwrap().extend(bytes);
    }
    files
}

/// Runs `check` on the test archive in both hash widths, opened both ways.
fn for_each_archive(check: impl Fn(&Opened, &[DiscManifest<u64>])) {
    let narrow = build::<u64>(HASH_TYPE_XXH3_64);
    let wide = build::<u128>(HASH_TYPE_XXH3_128);
    for (bytes, manifests) in [
        (&narrow.bytes, narrow.manifests.clone()),
        (&wide.bytes, wide.manifests.iter().map(with_u64_hash).collect()),
    ] {
        let reader = Reader::new(bytes.clone());
        for how in [Open::Memory, Open::Reader] {
            let archive = open(how, bytes, &reader)
                .unwrap_or_else(|status| panic!("{how:?}: {status:?}"));
            check(&archive, &manifests);
        }
    }
}

/// The manifest with its block hash narrowed, for the CUE sheet functions,
/// which ignore hashes.
fn with_u64_hash(manifest: &DiscManifest<u128>) -> DiscManifest<u64> {
    DiscManifest {
        files: manifest.files.clone(),
        lba_map: manifest.lba_map.clone(),
        rle_sector_map: manifest.rle_sector_map.clone(),
        audio_block_map: Vec::new(),
        data_stream_layout: Vec::new(),
        subheader_index: manifest.subheader_index.clone(),
        disc_exception_index: manifest.disc_exception_index.clone(),
        integrity_hash: manifest.integrity_hash,
    }
}

#[test]
fn an_archive_opened_either_way_describes_its_discs() {
    for_each_archive(|archive, _| {
        assert_eq!(archive.disc_count(), Ok(5));
        assert_eq!(archive.name(CLASH), Ok("clash.bin".into()));
        assert_eq!(archive.size(PLAIN), Ok(image().len() as u64));
        assert_eq!(archive.collection(OLD), Ok(NO_COLLECTION));
        assert_eq!(archive.collection(CLASH), Ok(1));
        assert_eq!(archive.keeps_layout(PLAIN), Ok(false));
        assert_eq!(archive.keeps_layout(GDROM), Ok(true));
        assert_eq!(archive.file_count(PLAIN), Ok(3));
        assert_eq!(archive.file_count(OLD), Ok(0));

        let names: Vec<_> = (0..3).map(|file| archive.file_name(PLAIN, file)).collect();
        assert_eq!(names, [Ok("a.bin".into()), Ok("empty.bin".into()), Ok("b.bin".into())]);
        let sizes: Vec<_> = (0..3).map(|file| archive.file_size(PLAIN, file)).collect();
        assert_eq!(sizes, [Ok(3 * 2352), Ok(0), Ok(2 * 2352)]);

        assert_eq!(archive.file_name(FOLDER, 2), Err(SsStatus::InvalidName));
        assert_eq!(archive.file_size(PLAIN, 3), Err(SsStatus::FileOutOfRange));
        assert_eq!(archive.size(5), Err(SsStatus::DiscOutOfRange));
    });
}

#[test]
fn a_null_archive_or_out_pointer_is_refused() {
    let built = build::<u64>(HASH_TYPE_XXH3_64);
    let reader = Reader::new(Vec::new());
    let archive = open(Open::Memory, &built.bytes, &reader).unwrap();

    // SAFETY: a null archive is what's tested; `out` is a local.
    let null_archive = get(|out| unsafe { ssmd_disc_size(ptr::null(), PLAIN, out) });
    assert_eq!(null_archive, Err(SsStatus::NullArgument));
    // SAFETY: the archive is open; a null out-pointer is what's tested.
    let null_out = unsafe { ssmd_disc_size(archive.archive, PLAIN, ptr::null_mut()) };
    assert_eq!(null_out, SsStatus::NullArgument);
}

#[test]
fn cue_sheets_are_the_library_s_for_the_layout_asked_for() {
    for_each_archive(|archive, manifests| {
        assert_eq!(
            archive.cue_sheet(PLAIN, false),
            Ok(generate_cue_string(&manifests[PLAIN], "plain.bin").unwrap())
        );
        assert_eq!(
            archive.cue_sheet(PLAIN, true),
            Ok(generate_split_cue_string(&manifests[PLAIN]).unwrap())
        );
        assert_eq!(archive.cue_sheet(GDROM, false), Err(SsStatus::SplitRequired));
        assert_eq!(archive.cue_sheet(OLD, true), Err(SsStatus::NoFileLayout));
    });
}

#[test]
fn a_disc_is_written_as_one_file() {
    for_each_archive(|archive, _| {
        let joined = Writer::default();
        assert_eq!(write(archive, PLAIN, false, &joined), SsStatus::Ok);
        assert_eq!(files_written(joined), [image()]);
    });
}

// Separate from the joined write so that the two can run in parallel
// under Miri, where each writes for about a minute and a half.
#[test]
fn a_disc_is_written_as_its_files() {
    for_each_archive(|archive, _| {
        let image = image();
        let split = Writer::default();
        assert_eq!(write(archive, PLAIN, true, &split), SsStatus::Ok);
        let (first, second) = image.split_at(3 * SECTOR);
        assert_eq!(files_written(split), [first.to_vec(), Vec::new(), second.to_vec()]);
    });
}

#[test]
fn sectors_are_read_in_runs_and_out_of_order() {
    for_each_archive(|archive, _| {
        let image = image();
        let mut reader = archive.disc_reader(PLAIN).unwrap();

        assert_eq!(reader.read(0, DISC_SECTORS), Ok(image.clone()));
        assert_eq!(reader.read(3, 1).as_deref(), Ok(&image[3 * SECTOR..4 * SECTOR]));
        assert_eq!(reader.read(1, 2).as_deref(), Ok(&image[SECTOR..3 * SECTOR]));
        assert_eq!(reader.read(5, 0), Ok(Vec::new()));
        assert_eq!(reader.read(4, 2), Err(SsStatus::ReadOutOfRange));
        // A count whose buffer length overflows is refused before the
        // buffer is used.
        let mut sector = [0_u8; SECTOR];
        // SAFETY: the reader is open; the library must refuse the count
        // without writing to `sector`.
        let huge = unsafe {
            ssmd_disc_reader_read(reader.reader, 1, usize::MAX, sector.as_mut_ptr())
        };
        assert_eq!(huge, SsStatus::ReadOutOfRange);

        assert!(matches!(archive.disc_reader(5), Err(SsStatus::DiscOutOfRange)));
    });
}

#[test]
fn a_null_reader_archive_or_buffer_is_refused() {
    let built = build::<u64>(HASH_TYPE_XXH3_64);
    let reader = Reader::new(Vec::new());
    let archive = open(Open::Memory, &built.bytes, &reader).unwrap();
    let disc_reader = archive.disc_reader(PLAIN).unwrap();
    let mut sector = [0_u8; SECTOR];

    // SAFETY: a null archive is what's tested; `out` is a local.
    let null_archive = get(|out| unsafe { ssmd_disc_reader_open(ptr::null(), PLAIN, out) });
    assert_eq!(null_archive.err(), Some(SsStatus::NullArgument));
    // SAFETY: the archive is open; a null out-pointer is what's tested.
    let null_out = unsafe { ssmd_disc_reader_open(archive.archive, PLAIN, ptr::null_mut()) };
    assert_eq!(null_out, SsStatus::NullArgument);
    // SAFETY: a null reader is what's tested; `sector` holds one sector.
    let null_reader = unsafe {
        ssmd_disc_reader_read(ptr::null_mut(), 0, 1, sector.as_mut_ptr())
    };
    assert_eq!(null_reader, SsStatus::NullArgument);
    // SAFETY: the reader is open; a null buffer is what's tested.
    let null_buffer = unsafe {
        ssmd_disc_reader_read(disc_reader.reader, 0, 1, ptr::null_mut())
    };
    assert_eq!(null_buffer, SsStatus::NullArgument);
    // SAFETY: a null reader is what's tested; it must be ignored.
    unsafe { ssmd_disc_reader_free(ptr::null_mut()) };
}

#[test]
fn a_disc_past_the_table_of_contents_or_whose_files_dont_add_up_isnt_opened() {
    let built = build_with::<u64>(HASH_TYPE_XXH3_64, |_, manifests| {
        // The archive has one more manifest than its table of contents
        // lists discs.
        manifests.push(manifests[PLAIN].clone());
        // Two discs whose files don't add up, one with clashing names too.
        manifests[PLAIN].files[0].sector_count += 1;
        manifests[CLASH].files[0].sector_count += 1;
    });
    let reader = Reader::new(Vec::new());
    let archive = open(Open::Memory, &built.bytes, &reader).unwrap();

    assert_eq!(archive.disc_count(), Ok(FOLDER + 1));
    assert!(matches!(archive.disc_reader(FOLDER + 1), Err(SsStatus::DiscOutOfRange)));
    for disc in [PLAIN, CLASH] {
        assert!(matches!(archive.disc_reader(disc), Err(SsStatus::DamagedData)), "disc {disc}");
    }
    // Discs without files, or with names that can't be file names, are
    // read by sector number alone.
    for disc in [GDROM, OLD, FOLDER] {
        assert!(archive.disc_reader(disc).is_ok(), "disc {disc}");
    }
}

#[test]
fn a_damaged_audio_block_is_damaged_data() {
    let mut built = build::<u64>(HASH_TYPE_XXH3_64);
    // Break the FLAC stream's marker, so it can't be decoded at all.
    built.bytes[built.prefix_len..built.prefix_len + 4].fill(0);
    let reader = Reader::new(Vec::new());
    let archive = open(Open::Memory, &built.bytes, &reader).unwrap();

    assert_eq!(archive.disc_reader(PLAIN).unwrap().read(0, 1), Err(SsStatus::DamagedData));
    assert_eq!(write(&archive, PLAIN, false, &Writer::default()), SsStatus::DamagedData);
}

#[test]
fn stored_data_past_the_end_of_the_archive_is_damaged_data() {
    let built = build::<u64>(HASH_TYPE_XXH3_64);
    // The metadata, without the stored data it points to.
    let cut = &built.bytes[..built.prefix_len];
    let reader = Reader::new(cut.to_vec());
    for how in [Open::Memory, Open::Reader] {
        let archive = open(how, cut, &reader).unwrap();
        assert_eq!(archive.disc_reader(PLAIN).unwrap().read(0, 1), Err(SsStatus::DamagedData), "{how:?}");
        assert_eq!(write(&archive, PLAIN, false, &Writer::default()), SsStatus::DamagedData, "{how:?}");
    }
}

#[test]
fn discs_that_cant_be_written_as_asked_are_refused_before_any_write() {
    let built = build::<u64>(HASH_TYPE_XXH3_64);
    let reader = Reader::new(Vec::new());
    let archive = open(Open::Memory, &built.bytes, &reader).unwrap();

    for (disc, split, expected) in [
        (GDROM, false, SsStatus::SplitRequired),
        (OLD, true, SsStatus::NoFileLayout),
        (CLASH, true, SsStatus::InvalidName),
        (FOLDER, true, SsStatus::InvalidName),
        (5, false, SsStatus::DiscOutOfRange),
    ] {
        let writer = Writer::default();
        assert_eq!(write(&archive, disc, split, &writer), expected, "disc {disc}");
        assert!(writer.calls.into_inner().unwrap().is_empty(), "disc {disc}");
    }

    // SAFETY: the archive is open; the null callback is what's tested.
    let status = unsafe {
        ssmd_disc_write(archive.archive, PLAIN, false, None, ptr::null_mut(), 1)
    };
    assert_eq!(status, SsStatus::NullArgument);
}

#[test]
fn a_failing_or_cancelling_callback_stops_the_write_with_its_status() {
    let built = build::<u64>(HASH_TYPE_XXH3_64);
    let cancelled = SsCallbackStatus::Cancelled as i32;
    let unknown = 7;

    for (status, expected) in [(cancelled, SsStatus::Cancelled), (unknown, SsStatus::CallbackError)] {
        // The write callback fails on its second call, the empty file.
        let reader = Reader::new(built.bytes.clone());
        let archive = open(Open::Reader, &built.bytes, &reader).unwrap();
        let opening = reader.reads.load(Ordering::Relaxed);
        let writer = Writer { fail_at: Some((1, status)), ..Writer::default() };
        assert_eq!(write(&archive, PLAIN, true, &writer), expected);

        // The read callback fails on the first read after opening.
        let reader = Reader::failing(built.bytes.clone(), opening, status);
        let archive = open(Open::Reader, &built.bytes, &reader).unwrap();
        assert_eq!(write(&archive, PLAIN, false, &Writer::default()), expected);
        assert_eq!(archive.disc_reader(PLAIN).unwrap().read(0, 1), Err(expected));
    }
}

#[test]
fn a_damaged_or_cut_short_archive_is_refused_on_opening() {
    let built = build::<u64>(HASH_TYPE_XXH3_64);
    let cut = &built.bytes[..built.prefix_len - 1];
    let reader = Reader::new(cut.to_vec());

    assert!(matches!(open(Open::Memory, &cut[..20], &reader), Err(SsStatus::InvalidArchive)));
    assert!(matches!(open(Open::Reader, cut, &reader), Err(SsStatus::ArchiveTooLarge)));

    let mut not_ssmd = built.bytes.clone();
    not_ssmd[..8].copy_from_slice(b"NOTSSMD!");
    assert!(matches!(open(Open::Memory, &not_ssmd, &reader), Err(SsStatus::InvalidArchive)));
}

/// A disc with data sectors: the data chunks are decompressed with zstd,
/// which Miri can't run. The CLI's baseline archive is a mixed-mode disc
/// made with a dictionary.
#[test]
#[cfg_attr(miri, ignore)]
fn a_disc_with_data_is_written_and_read_whole() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../cli_application/tests/fixtures/baseline/disc.ssmd"
    );
    let bytes = std::fs::read(path).unwrap();
    let reader = Reader::new(Vec::new());
    let archive = open(Open::Memory, &bytes, &reader).unwrap();

    let writer = Writer::default();
    assert_eq!(write(&archive, 0, false, &writer), SsStatus::Ok);
    let disc = files_written(writer).remove(0);
    assert_eq!(Ok(disc.len() as u64), archive.size(0));

    // Sector by sector, in order, as an emulator reads.
    let mut disc_reader = archive.disc_reader(0).unwrap();
    for (index, sector) in disc.chunks(SECTOR).enumerate() {
        let read = disc_reader.read(u32::try_from(index).unwrap(), 1).unwrap();
        assert!(read == sector, "sector {index} read back differently");
    }
}
