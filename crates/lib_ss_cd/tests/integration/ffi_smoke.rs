//! Calls the C exports directly from Rust, the way a C host would.
//!
//! The archive is built here from audio sectors only: writing or reading it
//! back decodes FLAC, which is Rust, and never zstd, which is C, so these
//! tests run under Miri too. The tests that need zstd are skipped there.
//!
//! The encoded audio and the sectors of the compressor tests' discs are
//! stored in `tests/fixtures`: building them took much of these tests' time
//! under Miri, and nextest runs each test in its own process, so every test
//! would build them again. The first CUE sheet a process parses is slow
//! there too, as it compiles the patterns, so checks that can share a
//! compressor are in one test.

use std::{
    ffi::{CStr, CString, c_char, c_void},
    marker::PhantomData,
    ptr,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicI32, AtomicU64, AtomicUsize, Ordering},
    },
};

use sprite_shrink::{
    HASH_TYPE_XXH3_64, HASH_TYPE_XXH3_128, MAX_DICTIONARY_SIZE, ChunkLocation,
    ChunkOptions, ChunkStorage, CompressOptions, CompressionResult,
    DictionaryTraining, FileHeader, Hashable,
    ffi::{
        SS_DICTIONARY_FAST, SS_DICTIONARY_FULL, SS_STORAGE_MEMORY,
        SS_STORAGE_SOURCE, SsChunkOptions, SsCompressOptions, SsCompressed,
        SsProgress, SsStage,
    },
    parse_file_header,
};
use sprite_shrink_cd::{
    NO_COLLECTION, ContentBlock, DiscArea, DiscFile, DiscIndex, DiscInput,
    DiscManifest, DiscTrack, RleSectorMap, SSMDFormatData, SSMDPrefix,
    SSMDTocEntry, SectorType, SpriteShrinkCDError, TrackSession, TrackType,
    build_ssmd_prefix, chunk_discs, compress_audio_block,
    decompress_flac_block,
    ffi::{
        SsCallbackStatus, SsStatus, SsmdArchive, SsmdCompressor, SsmdDiscInput,
        SsmdDiscReader, SsmdLayout, ssmd_archive_disc_count, ssmd_archive_free,
        ssmd_archive_open_memory, ssmd_archive_open_reader,
        ssmd_compressor_chunk, ssmd_compressor_compress, ssmd_compressor_free,
        ssmd_compressor_new, ssmd_compressor_set_progress,
        ssmd_compressor_test_compression, ssmd_compressor_unique_size,
        ssmd_compressor_verify, ssmd_disc_collection, ssmd_disc_cue_sheet,
        ssmd_disc_file_count, ssmd_disc_file_name, ssmd_disc_file_size,
        ssmd_disc_keeps_layout, ssmd_disc_name, ssmd_disc_reader_free,
        ssmd_disc_reader_open, ssmd_disc_reader_read, ssmd_disc_size,
        ssmd_disc_write, ssmd_string_free,
    },
    generate_cue_string, generate_split_cue_string, parse_cue_sheet,
    parse_ssmd_format_data, rebuild_sector_bitwise, track_files,
};
use sprite_shrink_test_support::assert_bytes_eq;
use xxhash_rust::xxh3::xxh3_64;

const SECTOR: usize = 2352;
const DISC_SECTORS: usize = 5;

/// The discs in the test archive, by index.
const PLAIN: usize = 0;
const GDROM: usize = 1;
const CLASH: usize = 2;
const FOLDER: usize = 3;

/// The layouts as the C functions take them.
const JOINED: u32 = SsmdLayout::Joined as u32;
const ORIGINAL: u32 = SsmdLayout::Original as u32;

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
        DiscFile {
            name: names[1].to_string(),
            sector_count: 0,
            tracks: Vec::new(),
        },
        DiscFile {
            name: names[2].to_string(),
            sector_count: 2,
            tracks: vec![track(2, second_area)],
        },
    ]
}

fn manifest<H: Copy>(
    files: Vec<DiscFile>,
    hash: H,
    image: &[u8],
) -> DiscManifest<H> {
    DiscManifest {
        files,
        lba_map: vec![(0, 150)],
        rle_sector_map: RleSectorMap {
            runs: vec![(
                u32::try_from(DISC_SECTORS).unwrap(),
                SectorType::Audio,
            )],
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
/// - `CLASH`, whose file names differ only in case;
/// - `FOLDER`, with a file name that has a folder in it, and in no
///   collection.
struct TestArchive<H> {
    bytes: Vec<u8>,
    /// The length of the metadata before the audio.
    prefix_len: usize,
    manifests: Vec<DiscManifest<H>>,
}

fn build<H: Hashable>() -> TestArchive<H> {
    build_with(|_, _| {})
}

/// The test archive, with its table of contents and manifests changed by
/// `edit` before they're written.
fn build_with<H: Hashable>(
    edit: impl FnOnce(&mut Vec<SSMDTocEntry>, &mut Vec<DiscManifest<H>>),
) -> TestArchive<H> {
    let image = image();
    let hash = H::from_bytes_with_seed(&image);
    let flac = AUDIO_BLOCK;
    let flac_len = u32::try_from(flac.len()).unwrap();

    let names = ["plain.bin", "gdrom.bin", "clash.bin", "folder.bin"];
    let collections = [0, 0, 1, NO_COLLECTION];
    let mut toc: Vec<SSMDTocEntry> = names
        .iter()
        .zip(collections)
        .map(|(name, collection_id)| SSMDTocEntry {
            filename: (*name).to_string(),
            collection_id,
            uncompressed_size: image.len() as u64,
        })
        .collect();
    let mut manifests = vec![
        manifest(
            three_files(
                ["a.bin", "empty.bin", "b.bin"],
                DiscArea::SingleDensity,
            ),
            hash,
            &image,
        ),
        manifest(
            three_files(["g1.bin", "g0.bin", "g2.bin"], DiscArea::HighDensity),
            hash,
            &image,
        ),
        manifest(
            three_files(
                ["Track.bin", "empty.bin", "track.BIN"],
                DiscArea::SingleDensity,
            ),
            hash,
            &image,
        ),
        manifest(
            three_files(
                ["a.bin", "empty.bin", "sub/b.bin"],
                DiscArea::SingleDensity,
            ),
            hash,
            &image,
        ),
    ];
    edit(&mut toc, &mut manifests);

    let comp = CompressionResult {
        dictionary: Vec::new(),
        dictionary_size: 0,
        enc_chunk_index: Vec::new(),
        enc_chunk_index_size: 0,
    };
    let audio_block_index =
        [(hash, ChunkLocation { offset: 0, compressed_length: flac_len })];
    let mut bytes = build_ssmd_prefix(&SSMDPrefix {
        toc: &toc,
        disc_manifests: &manifests,
        comp: &comp,
        audio_block_index: &audio_block_index,
        exception_index: &[],
        subheader_table: &[],
        exception_blob: &[],
        audio_blob_size: flac.len() as u64,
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
    /// The end of the furthest read so far.
    furthest: AtomicU64,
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
            furthest: AtomicU64::new(0),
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
    reader.furthest.fetch_max(offset + length as u64, Ordering::Relaxed);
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

fn open<'a>(
    how: Open,
    bytes: &'a [u8],
    reader: &'a Reader,
) -> Result<Opened<'a>, SsStatus> {
    let mut archive = ptr::null_mut();
    let status = match how {
        // SAFETY: `bytes` outlives the returned `Opened`, which frees the
        // archive, and isn't written meanwhile; `archive` is a local.
        Open::Memory => unsafe {
            ssmd_archive_open_memory(
                bytes.as_ptr(),
                bytes.len(),
                &raw mut archive,
            )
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
fn get<T: Default>(
    call: impl FnOnce(*mut T) -> SsStatus,
) -> Result<T, SsStatus> {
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
        SsStatus::Ok => {
            // SAFETY: on success the library wrote a nul-terminated string
            // that lives as long as the archive, which `_archive` borrows.
            let name = unsafe { CStr::from_ptr(name) };
            Ok(name.to_string_lossy().into_owned())
        }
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

    fn file_count(&self, disc: usize, layout: u32) -> Result<usize, SsStatus> {
        // SAFETY: the archive is open and `out` is a local from `get`.
        get(|out| unsafe {
            ssmd_disc_file_count(self.archive, disc, layout, out)
        })
    }

    fn file_name(
        &self,
        disc: usize,
        layout: SsmdLayout,
        file: usize,
    ) -> Result<String, SsStatus> {
        // SAFETY: the archive is open and `out` is a local from `get_str`.
        get_str(self, |out| unsafe {
            ssmd_disc_file_name(self.archive, disc, layout as u32, file, out)
        })
    }

    fn file_size(
        &self,
        disc: usize,
        layout: SsmdLayout,
        file: usize,
    ) -> Result<u64, SsStatus> {
        // SAFETY: the archive is open and `out` is a local from `get`.
        get(|out| unsafe {
            ssmd_disc_file_size(self.archive, disc, layout as u32, file, out)
        })
    }

    /// The CUE sheet, or `InternalError` if its length isn't the one
    /// reported.
    fn cue_sheet(
        &self,
        disc: usize,
        layout: SsmdLayout,
    ) -> Result<String, SsStatus> {
        let mut sheet = ptr::null_mut();
        let mut len = 0;
        // SAFETY: the archive is open, and both out-pointers are locals.
        let status = unsafe {
            ssmd_disc_cue_sheet(
                self.archive,
                disc,
                layout as u32,
                &raw mut sheet,
                &raw mut len,
            )
        };
        if status != SsStatus::Ok {
            return Err(status);
        }
        // SAFETY: on success `sheet` is a nul-terminated string, the
        // caller's until freed below.
        let text =
            unsafe { CStr::from_ptr(sheet) }.to_string_lossy().into_owned();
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
            ssmd_disc_reader_read(
                self.reader,
                first,
                count,
                buffer.as_mut_ptr(),
            )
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

/// Writes disc `disc` as `layout`, an `SsmdLayout` or any other number.
fn write(
    archive: &Opened,
    disc: usize,
    layout: u32,
    writer: &Writer,
) -> SsStatus {
    // SAFETY: the archive is open, and `writer` outlives the call.
    unsafe {
        ssmd_disc_write(
            archive.archive,
            disc,
            layout,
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
    let narrow = build::<u64>();
    let wide = build::<u128>();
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
        assert_eq!(archive.disc_count(), Ok(FOLDER + 1));
        assert_eq!(archive.name(CLASH), Ok("clash.bin".into()));
        assert_eq!(archive.size(PLAIN), Ok(image().len() as u64));
        assert_eq!(archive.collection(CLASH), Ok(1));
        assert_eq!(archive.collection(FOLDER), Ok(NO_COLLECTION));
        assert_eq!(archive.keeps_layout(PLAIN), Ok(false));
        assert_eq!(archive.keeps_layout(GDROM), Ok(true));
        assert_eq!(archive.size(FOLDER + 1), Err(SsStatus::DiscOutOfRange));
    });
}

#[test]
fn each_layout_gives_its_files() {
    use SsmdLayout::{Joined, Original, Tracks};
    for_each_archive(|archive, _| {
        let files = |disc, layout: SsmdLayout| {
            let count = archive.file_count(disc, layout as u32).unwrap();
            (0..count)
                .map(|file| {
                    (
                        archive.file_name(disc, layout, file).unwrap(),
                        archive.file_size(disc, layout, file).unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let joined = [("plain.bin".into(), 5 * 2352)];
        assert_eq!(files(PLAIN, Joined), joined);
        let original = [
            ("a.bin".into(), 3 * 2352),
            ("empty.bin".into(), 0),
            ("b.bin".into(), 2 * 2352),
        ];
        assert_eq!(files(PLAIN, Original), original);
        // The empty file has no track, so no file of its own.
        let tracks = [
            ("plain (Track 1).bin".into(), 3 * 2352),
            ("plain (Track 2).bin".into(), 2 * 2352),
        ];
        assert_eq!(files(PLAIN, Tracks), tracks);

        assert_eq!(
            archive.file_name(FOLDER, Original, 2),
            Err(SsStatus::InvalidName)
        );
        assert_eq!(
            archive.file_size(PLAIN, Original, 3),
            Err(SsStatus::FileOutOfRange)
        );
        assert_eq!(
            archive.file_count(GDROM, Joined as u32),
            Err(SsStatus::SplitRequired)
        );
        assert_eq!(
            archive.file_count(PLAIN, 3),
            Err(SsStatus::InvalidArgument)
        );
    });
}

#[test]
fn a_null_archive_or_out_pointer_is_refused() {
    let built = build::<u64>();
    let reader = Reader::new(Vec::new());
    let archive = open(Open::Memory, &built.bytes, &reader).unwrap();

    // SAFETY: a null archive is what's tested; `out` is a local.
    let null_archive =
        get(|out| unsafe { ssmd_disc_size(ptr::null(), PLAIN, out) });
    assert_eq!(null_archive, Err(SsStatus::NullArgument));
    // SAFETY: the archive is open; a null out-pointer is what's tested.
    let null_out =
        unsafe { ssmd_disc_size(archive.archive, PLAIN, ptr::null_mut()) };
    assert_eq!(null_out, SsStatus::NullArgument);
}

#[test]
fn cue_sheets_are_the_library_s_for_the_layout_asked_for() {
    for_each_archive(|archive, manifests| {
        let plain = &manifests[PLAIN];
        assert_eq!(
            archive.cue_sheet(PLAIN, SsmdLayout::Joined),
            Ok(generate_cue_string(plain, "plain.bin"))
        );
        assert_eq!(
            archive.cue_sheet(PLAIN, SsmdLayout::Original),
            Ok(generate_split_cue_string(&plain.files))
        );
        assert_eq!(
            archive.cue_sheet(PLAIN, SsmdLayout::Tracks),
            Ok(generate_split_cue_string(
                &track_files(plain, "plain.bin").unwrap()
            ))
        );
        assert_eq!(
            archive.cue_sheet(GDROM, SsmdLayout::Joined),
            Err(SsStatus::SplitRequired)
        );
    });
}

#[test]
fn a_disc_is_written_as_one_file() {
    for_each_archive(|archive, _| {
        let joined = Writer::default();
        assert_eq!(write(archive, PLAIN, JOINED, &joined), SsStatus::Ok);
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
        assert_eq!(write(archive, PLAIN, ORIGINAL, &split), SsStatus::Ok);
        let (first, second) = image.split_at(3 * SECTOR);
        assert_eq!(
            files_written(split),
            [first.to_vec(), Vec::new(), second.to_vec()]
        );
    });
}

#[test]
fn sectors_are_read_in_runs_and_out_of_order() {
    for_each_archive(|archive, _| {
        let image = image();
        let mut reader = archive.disc_reader(PLAIN).unwrap();

        assert_eq!(reader.read(0, DISC_SECTORS), Ok(image.clone()));
        assert_eq!(
            reader.read(3, 1).as_deref(),
            Ok(&image[3 * SECTOR..4 * SECTOR])
        );
        assert_eq!(
            reader.read(1, 2).as_deref(),
            Ok(&image[SECTOR..3 * SECTOR])
        );
        assert_eq!(reader.read(5, 0), Ok(Vec::new()));
        assert_eq!(reader.read(4, 2), Err(SsStatus::ReadOutOfRange));
        // A count whose buffer length overflows is refused before the
        // buffer is used.
        let mut sector = [0_u8; SECTOR];
        // SAFETY: the reader is open; the library must refuse the count
        // without writing to `sector`.
        let huge = unsafe {
            ssmd_disc_reader_read(
                reader.reader,
                1,
                usize::MAX,
                sector.as_mut_ptr(),
            )
        };
        assert_eq!(huge, SsStatus::ReadOutOfRange);

        assert!(matches!(
            archive.disc_reader(5),
            Err(SsStatus::DiscOutOfRange)
        ));
    });
}

#[test]
fn a_null_reader_archive_or_buffer_is_refused() {
    let built = build::<u64>();
    let reader = Reader::new(Vec::new());
    let archive = open(Open::Memory, &built.bytes, &reader).unwrap();
    let disc_reader = archive.disc_reader(PLAIN).unwrap();
    let mut sector = [0_u8; SECTOR];

    // SAFETY: a null archive is what's tested; `out` is a local.
    let null_archive =
        get(|out| unsafe { ssmd_disc_reader_open(ptr::null(), PLAIN, out) });
    assert_eq!(null_archive.err(), Some(SsStatus::NullArgument));
    // SAFETY: the archive is open; a null out-pointer is what's tested.
    let null_out = unsafe {
        ssmd_disc_reader_open(archive.archive, PLAIN, ptr::null_mut())
    };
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
    let built = build_with::<u64>(|_, manifests| {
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
    assert!(matches!(
        archive.disc_reader(FOLDER + 1),
        Err(SsStatus::DiscOutOfRange)
    ));
    for disc in [PLAIN, CLASH] {
        assert!(
            matches!(archive.disc_reader(disc), Err(SsStatus::DamagedData)),
            "disc {disc}"
        );
    }
    // Discs with names that can't be file names are read by sector number
    // alone.
    for disc in [GDROM, FOLDER] {
        assert!(archive.disc_reader(disc).is_ok(), "disc {disc}");
    }
}

#[test]
fn a_damaged_audio_block_is_damaged_data() {
    let mut built = build::<u64>();
    // Break the FLAC stream's marker, so it can't be decoded at all.
    built.bytes[built.prefix_len..built.prefix_len + 4].fill(0);
    let reader = Reader::new(Vec::new());
    let archive = open(Open::Memory, &built.bytes, &reader).unwrap();

    assert_eq!(
        archive.disc_reader(PLAIN).unwrap().read(0, 1),
        Err(SsStatus::DamagedData)
    );
    assert_eq!(
        write(&archive, PLAIN, JOINED, &Writer::default()),
        SsStatus::DamagedData
    );
}

#[test]
fn stored_data_past_the_end_of_the_archive_is_damaged_data() {
    let built = build::<u64>();
    // The metadata, without the stored data it points to.
    let cut = &built.bytes[..built.prefix_len];
    let reader = Reader::new(cut.to_vec());
    for how in [Open::Memory, Open::Reader] {
        let archive = open(how, cut, &reader).unwrap();
        assert_eq!(
            archive.disc_reader(PLAIN).unwrap().read(0, 1),
            Err(SsStatus::DamagedData),
            "{how:?}"
        );
        assert_eq!(
            write(&archive, PLAIN, JOINED, &Writer::default()),
            SsStatus::DamagedData,
            "{how:?}"
        );
    }
}

#[test]
fn discs_that_cant_be_written_as_asked_are_refused_before_any_write() {
    let built = build::<u64>();
    let reader = Reader::new(Vec::new());
    let archive = open(Open::Memory, &built.bytes, &reader).unwrap();

    for (disc, layout, expected) in [
        (GDROM, JOINED, SsStatus::SplitRequired),
        (CLASH, ORIGINAL, SsStatus::InvalidName),
        (FOLDER, ORIGINAL, SsStatus::InvalidName),
        (FOLDER + 1, JOINED, SsStatus::DiscOutOfRange),
        (PLAIN, 3, SsStatus::InvalidArgument),
    ] {
        let writer = Writer::default();
        assert_eq!(
            write(&archive, disc, layout, &writer),
            expected,
            "disc {disc}"
        );
        assert!(writer.calls.into_inner().unwrap().is_empty(), "disc {disc}");
    }

    // SAFETY: the archive is open; the null callback is what's tested.
    let status = unsafe {
        ssmd_disc_write(
            archive.archive,
            PLAIN,
            JOINED,
            None,
            ptr::null_mut(),
            1,
        )
    };
    assert_eq!(status, SsStatus::NullArgument);
}

#[test]
fn a_failing_or_cancelling_callback_stops_the_write_with_its_status() {
    let built = build::<u64>();
    let cancelled = SsCallbackStatus::Cancelled as i32;
    let unknown = 7;

    for (status, expected) in
        [(cancelled, SsStatus::Cancelled), (unknown, SsStatus::CallbackError)]
    {
        // The write callback fails on its second call, the empty file.
        let reader = Reader::new(built.bytes.clone());
        let archive = open(Open::Reader, &built.bytes, &reader).unwrap();
        let opening = reader.reads.load(Ordering::Relaxed);
        let writer = Writer { fail_at: Some((1, status)), ..Writer::default() };
        assert_eq!(write(&archive, PLAIN, ORIGINAL, &writer), expected);

        // The read callback fails on the first read after opening.
        let reader = Reader::failing(built.bytes.clone(), opening, status);
        let archive = open(Open::Reader, &built.bytes, &reader).unwrap();
        assert_eq!(
            write(&archive, PLAIN, JOINED, &Writer::default()),
            expected
        );
        assert_eq!(
            archive.disc_reader(PLAIN).unwrap().read(0, 1),
            Err(expected)
        );
    }
}

/*Opening read the archive up to `audio_data.offset`, which nothing checks
is right after the metadata: a damaged one could load the whole archive.*/
#[test]
fn opening_reads_only_the_metadata_even_with_a_gap_before_the_audio() {
    const GAP: usize = 64 * 1024;
    let built = build::<u64>();
    let mut bytes = built.bytes[..built.prefix_len].to_vec();
    bytes.resize(built.prefix_len + GAP, 0);
    bytes.extend_from_slice(&built.bytes[built.prefix_len..]);

    let header =
        parse_file_header(&bytes[..FileHeader::HEADER_SIZE as usize]).unwrap();
    let start = header.format_data_offset as usize;
    let end = start + usize::try_from(SSMDFormatData::SIZE).unwrap();
    let mut format_data = parse_ssmd_format_data(&bytes[start..end]).unwrap();
    format_data.audio_data.offset += GAP as u64;
    format_data.data_offset += GAP as u64;
    bytes[start..end].copy_from_slice(&format_data.to_le_bytes());

    let reader = Reader::new(bytes.clone());
    let archive = open(Open::Reader, &bytes, &reader).unwrap();
    assert_eq!(
        reader.furthest.load(Ordering::Relaxed),
        built.prefix_len as u64
    );
    // The audio is still found past the gap.
    assert_eq!(
        archive.disc_reader(PLAIN).unwrap().read(0, 1).unwrap(),
        image()[..SECTOR]
    );
}

/*A damaged section length that kept the section inside the archive made
opening read up to the archive's end, and the in-memory open accepted it.*/
#[test]
fn a_section_reaching_into_the_audio_is_refused_before_reading_it() {
    let built = build::<u64>();
    let mut bytes = built.bytes.clone();
    let header =
        parse_file_header(&bytes[..FileHeader::HEADER_SIZE as usize]).unwrap();
    let start = header.format_data_offset as usize;
    let end = start + usize::try_from(SSMDFormatData::SIZE).unwrap();
    let mut format_data = parse_ssmd_format_data(&bytes[start..end]).unwrap();
    format_data.exception_data.length =
        bytes.len() as u64 - format_data.exception_data.offset;
    bytes[start..end].copy_from_slice(&format_data.to_le_bytes());

    let reader = Reader::new(bytes.clone());
    assert!(matches!(
        open(Open::Reader, &bytes, &reader),
        Err(SsStatus::InvalidArchive)
    ));
    // Only the header and format data were read.
    assert_eq!(reader.furthest.load(Ordering::Relaxed), end as u64);
    assert!(matches!(
        open(Open::Memory, &bytes, &reader),
        Err(SsStatus::InvalidArchive)
    ));
}

#[test]
fn a_damaged_or_cut_short_archive_is_refused_on_opening() {
    let built = build::<u64>();
    let cut = &built.bytes[..built.prefix_len - 1];
    let reader = Reader::new(cut.to_vec());

    assert!(matches!(
        open(Open::Memory, &cut[..20], &reader),
        Err(SsStatus::InvalidArchive)
    ));
    assert!(matches!(
        open(Open::Reader, cut, &reader),
        Err(SsStatus::ArchiveTooLarge)
    ));

    let mut not_ssmd = built.bytes.clone();
    not_ssmd[..8].copy_from_slice(b"NOTSSMD!");
    assert!(matches!(
        open(Open::Memory, &not_ssmd, &reader),
        Err(SsStatus::InvalidArchive)
    ));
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
    assert_eq!(write(&archive, 0, JOINED, &writer), SsStatus::Ok);
    let disc = files_written(writer).remove(0);
    assert_eq!(Ok(disc.len() as u64), archive.size(0));

    // Sector by sector, in order, as an emulator reads.
    let mut disc_reader = archive.disc_reader(0).unwrap();
    for (index, sector) in disc.chunks(SECTOR).enumerate() {
        let read = disc_reader.read(u32::try_from(index).unwrap(), 1).unwrap();
        assert!(read == sector, "sector {index} read back differently");
    }
}

// Compressing through the compressor

/// The window every compressor test chunks with.
const WINDOW_SIZE: u64 = 512;
/// The threads every compressor test runs on. One under Miri: two
/// threads can contend for one of `DashMap`'s locks, and the waiting thread
/// parks through `parking_lot_core`, whose futex call Miri reports as
/// undefined behaviour (it passes an `&AtomicI32` where the system call
/// takes a `*mut u32`). The calls through the C interface are the same on
/// one thread.
const WORKER_COUNT: usize = if cfg!(miri) { 1 } else { 2 };

/// `len` bytes from a fixed-seed xorshift: they don't repeat, so data cuts
/// into many chunks and audio doesn't shrink.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect()
}

/// `sectors` Mode 1 sectors, numbered from the start of a disc, whose user
/// data is `seed`'s noise.
fn mode1_sectors(seed: u64, sectors: u32) -> Vec<u8> {
    let data = noise(seed, sectors as usize * 2048);
    data.chunks(2048)
        .zip(0..)
        .flat_map(|(user_data, index)| {
            // Real discs start at MSF 00:02:00, frame 150.
            rebuild_sector_bitwise(
                user_data,
                &[0; 8],
                SectorType::Mode1,
                150 + index,
                None,
            )
            .unwrap()
        })
        .collect()
}

/// One disc as a host holds it: its name, CUE sheet and files.
struct HostDisc {
    name: CString,
    cue_sheet: CString,
    files: Vec<Vec<u8>>,
}

/// The discs' sectors: six of data, which both discs have, then four of
/// audio for the first disc and three for the second.
/// [`the_stored_sectors_are_the_generated_ones`] checks them.
const STORED_SECTORS: &[u8] =
    include_bytes!("../fixtures/ffi_compressor_discs.bin");

#[test]
#[cfg_attr(miri, ignore = "slow, and checks only test data")]
fn the_stored_sectors_are_the_generated_ones() {
    let generated =
        [mode1_sectors(1, 6), noise(2, 4 * SECTOR), noise(3, 3 * SECTOR)];
    assert_bytes_eq(STORED_SECTORS, &generated.concat(), "stored sectors");
}

/// Two discs sharing their data: one in one file, the other split into a
/// data file and an audio file.
fn host_discs() -> Vec<HostDisc> {
    let (one, two_audio) = STORED_SECTORS.split_at(10 * SECTOR);
    let data = &one[..6 * SECTOR];
    vec![
        HostDisc {
            name: c"One".into(),
            cue_sheet: c"FILE \"one.bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    INDEX 01 00:00:06\n".into(),
            files: vec![one.to_vec()],
        },
        HostDisc {
            name: c"Two".into(),
            cue_sheet: c"FILE \"two (data).bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\nFILE \"two (audio).bin\" BINARY\n  TRACK 02 AUDIO\n    INDEX 01 00:00:00\n".into(),
            files: vec![data.to_vec(), two_audio.to_vec()],
        },
    ]
}

/// The host side of the size and read callbacks: the discs, the status to
/// return from size or read call number `fail_*_at` (from 0) on, and the
/// file names the size callback was given.
struct Host {
    discs: Vec<HostDisc>,
    fail_size_at: Option<(usize, i32)>,
    fail_read_at: Option<(usize, i32)>,
    sizes: Mutex<Vec<String>>,
    reads: AtomicUsize,
}

impl Host {
    fn new(discs: Vec<HostDisc>) -> Self {
        Self {
            discs,
            fail_size_at: None,
            fail_read_at: None,
            sizes: Mutex::new(Vec::new()),
            reads: AtomicUsize::new(0),
        }
    }

    /// The discs as `ssmd_compressor_new` takes them, pointing into
    /// `self`.
    fn c_discs(&self) -> Vec<SsmdDiscInput> {
        self.discs
            .iter()
            .map(|disc| SsmdDiscInput {
                name: disc.name.as_ptr(),
                cue_sheet: disc.cue_sheet.as_ptr(),
                collection_id: 0,
            })
            .collect()
    }

    fn file(&self, disc: usize, file: usize) -> Option<&Vec<u8>> {
        self.discs.get(disc)?.files.get(file)
    }

    fn total_size(&self) -> u64 {
        self.discs
            .iter()
            .flat_map(|disc| &disc.files)
            .map(|file| file.len() as u64)
            .sum()
    }
}

unsafe extern "C" fn file_size(
    user_data: *mut c_void,
    disc: usize,
    file: usize,
    name: *const c_char,
    out_size: *mut u64,
) -> i32 {
    // SAFETY: these tests pass a `Host` that outlives the compressor.
    let host = unsafe { &*user_data.cast::<Host>() };
    // SAFETY: the library passes a nul-terminated name, valid for the call.
    let name = unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned();
    let mut sizes = host.sizes.lock().unwrap_or_else(PoisonError::into_inner);
    sizes.push(name);
    if let Some((at, status)) = host.fail_size_at
        && sizes.len() > at
    {
        return status;
    }
    let Some(bytes) = host.file(disc, file) else {
        return SsCallbackStatus::Error as i32;
    };
    // SAFETY: the library passes a `u64` to write to.
    unsafe { out_size.write(bytes.len() as u64) };
    SsCallbackStatus::Ok as i32
}

unsafe extern "C" fn read_file(
    user_data: *mut c_void,
    disc: usize,
    file: usize,
    offset: u64,
    buffer: *mut u8,
    length: usize,
) -> i32 {
    // SAFETY: these tests pass a `Host` that outlives the compressor, and
    // only read it, from any thread.
    let host = unsafe { &*user_data.cast::<Host>() };
    let read = host.reads.fetch_add(1, Ordering::SeqCst);
    if let Some((at, status)) = host.fail_read_at
        && read >= at
    {
        return status;
    }
    let bytes = host.file(disc, file).and_then(|data| {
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

/// Everything a compress call wrote, and how many calls wrote it.
#[derive(Default)]
struct Sink {
    data: Vec<u8>,
    writes: usize,
}

unsafe extern "C" fn collect(
    user_data: *mut c_void,
    data: *const u8,
    length: usize,
) -> i32 {
    // SAFETY: these tests pass a `Sink` borrowed for the call, used on
    // this thread only.
    let sink = unsafe { &mut *user_data.cast::<Sink>() };
    // SAFETY: the library passes `length` readable bytes.
    sink.data
        .extend_from_slice(unsafe { std::slice::from_raw_parts(data, length) });
    sink.writes += 1;
    SsCallbackStatus::Ok as i32
}

/// A compressor, freed when dropped. It borrows its host and progress
/// log, which its callbacks read.
struct Compressor<'a> {
    compressor: *mut SsmdCompressor,
    _host: PhantomData<&'a ()>,
}

impl Drop for Compressor<'_> {
    fn drop(&mut self) {
        // SAFETY: `compressor` came from `ssmd_compressor_new` and is freed
        // once, here.
        unsafe { ssmd_compressor_free(self.compressor) };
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
        compression_level: 3,
        dictionary_size: 4096,
        dictionary_training: SS_DICTIONARY_FAST,
        worker_count: WORKER_COUNT,
    }
}

/// `ssmd_compressor_new` with `host`'s discs as `c_discs` gives them.
fn new_compressor(
    host: &Host,
    c_discs: &[SsmdDiscInput],
) -> Result<*mut SsmdCompressor, SsStatus> {
    let mut compressor = ptr::null_mut();
    // SAFETY: `c_discs` points into `host`, alive for the call; the
    // callbacks are thread-safe with a `Host`, which the caller keeps
    // alive as long as the compressor. `compressor` is a local.
    let status = unsafe {
        ssmd_compressor_new(
            c_discs.as_ptr(),
            c_discs.len(),
            Some(file_size),
            Some(read_file),
            ptr::from_ref(host).cast_mut().cast(),
            &raw mut compressor,
        )
    };
    match status {
        SsStatus::Ok => Ok(compressor),
        status => Err(status),
    }
}

impl<'a> Compressor<'a> {
    fn new(host: &'a Host) -> Result<Self, SsStatus> {
        new_compressor(host, &host.c_discs())
            .map(|compressor| Self { compressor, _host: PhantomData })
    }

    fn log_progress_to(&mut self, log: &'a ProgressLog) {
        // SAFETY: the compressor is live, and `log_progress` may be called
        // from any thread with a `ProgressLog`, which outlives the
        // compressor, which borrows it.
        let status = unsafe {
            ssmd_compressor_set_progress(
                self.compressor,
                Some(log_progress),
                ptr::from_ref(log).cast_mut().cast(),
            )
        };
        assert_eq!(status, SsStatus::Ok);
    }

    fn chunk(&mut self, options: SsChunkOptions) -> SsStatus {
        // SAFETY: the compressor is live and used by this thread only.
        unsafe { ssmd_compressor_chunk(self.compressor, options) }
    }

    fn unique_size(&self) -> Result<u64, SsStatus> {
        let mut size = 0;
        // SAFETY: the compressor is live and `size` is a local.
        match unsafe {
            ssmd_compressor_unique_size(self.compressor, &raw mut size)
        } {
            SsStatus::Ok => Ok(size),
            status => Err(status),
        }
    }

    fn verify(&mut self) -> SsStatus {
        // SAFETY: the compressor is live and used by this thread only.
        unsafe { ssmd_compressor_verify(self.compressor, WORKER_COUNT) }
    }

    fn test_compression(
        &mut self,
        dictionary_size: u64,
    ) -> Result<u64, SsStatus> {
        let mut size = 0;
        // SAFETY: the compressor is live and used by this thread only, and
        // `size` is a local.
        match unsafe {
            ssmd_compressor_test_compression(
                self.compressor,
                3,
                dictionary_size,
                WORKER_COUNT,
                &raw mut size,
            )
        } {
            SsStatus::Ok => Ok(size),
            status => Err(status),
        }
    }

    /// The archive, the prefix and then everything written, compressed
    /// with `options`.
    fn compress_with(
        &mut self,
        options: SsCompressOptions,
    ) -> Result<Vec<u8>, SsStatus> {
        self.compress_to(options, &mut Sink::default())
    }

    /// As `compress_with`, writing to `sink`.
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
            ssmd_compressor_compress(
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
        let mut archive =
            unsafe { std::slice::from_raw_parts(out.prefix, out.prefix_len) }
                .to_vec();
        archive.extend_from_slice(&sink.data);
        Ok(archive)
    }
}

/// `host`'s discs compressed with the Rust API, in memory, with the
/// settings the compressor tests use.
fn rust_disc_archive<H>(host: &Host) -> Vec<u8>
where
    H: Hashable,
{
    let files: Arc<Vec<Vec<Vec<u8>>>> =
        Arc::new(host.discs.iter().map(|disc| disc.files.clone()).collect());
    let discs = host
        .discs
        .iter()
        .map(|disc| DiscInput {
            sheet: parse_cue_sheet(
                disc.name.to_str().unwrap(),
                disc.cue_sheet.to_str().unwrap(),
            )
            .unwrap(),
            file_sizes: disc
                .files
                .iter()
                .map(|file| file.len() as u64)
                .collect(),
            collection_id: 0,
        })
        .collect();
    let read = move |disc: usize, file: usize, offset: u64, buf: &mut [u8]| {
        let start = usize::try_from(offset).unwrap();
        buf.copy_from_slice(&files[disc][file][start..start + buf.len()]);
        Ok::<_, SpriteShrinkCDError>(())
    };
    let options = ChunkOptions {
        window_size: WINDOW_SIZE,
        worker_threads: WORKER_COUNT,
        storage: ChunkStorage::Memory,
    };
    let chunked =
        chunk_discs::<H, _, _, _, _>(discs, read, || false, options, |_| {})
            .unwrap();
    let c_options = compress_options();
    let options = CompressOptions {
        compression_level: c_options.compression_level,
        dictionary_size: c_options.dictionary_size,
        dictionary_training: DictionaryTraining::Fast,
        worker_threads: WORKER_COUNT,
    };
    let mut stored = Vec::new();
    let write = |bytes: &[u8]| {
        stored.extend_from_slice(bytes);
        Ok::<_, SpriteShrinkCDError>(())
    };
    let mut archive = chunked.compress(options, write, |_| {}).unwrap().prefix;
    archive.extend(stored);
    archive
}

const STORAGES: [u8; 2] = [SS_STORAGE_MEMORY, SS_STORAGE_SOURCE];

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn the_compressor_builds_the_archive_the_rust_api_builds() {
    let host = Host::new(host_discs());
    let expected = [
        (HASH_TYPE_XXH3_64, rust_disc_archive::<u64>(&host)),
        (HASH_TYPE_XXH3_128, rust_disc_archive::<u128>(&host)),
    ];
    for (hash_type, rust) in expected {
        for storage in STORAGES {
            let case = format!("hash type {hash_type}, storage {storage}");
            let mut compressor = Compressor::new(&host).unwrap();
            // A trial at another window size first, as auto-tune would: the
            // compressor keeps its classification of the discs, and the
            // archive is still the one the Rust API builds.
            let trial = SsChunkOptions {
                window_size: WINDOW_SIZE * 2,
                ..chunk_options(hash_type, storage)
            };
            assert_eq!(compressor.chunk(trial), SsStatus::Ok, "{case}");
            assert!(compressor.test_compression(4096).unwrap() > 0, "{case}");
            assert_eq!(
                compressor.chunk(chunk_options(hash_type, storage)),
                SsStatus::Ok,
                "{case}"
            );
            assert_eq!(compressor.verify(), SsStatus::Ok, "{case}");
            let archive = compressor.compress_with(compress_options()).unwrap();
            assert_bytes_eq(&archive, &rust, &case);

            // Only freeing is left.
            assert_eq!(
                compressor.chunk(chunk_options(hash_type, storage)),
                SsStatus::OutOfOrder
            );
            assert_eq!(compressor.verify(), SsStatus::OutOfOrder);
            assert_eq!(
                compressor.compress_with(compress_options()),
                Err(SsStatus::OutOfOrder)
            );
        }
    }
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
fn discs_are_chunked_and_verified_through_the_compressor() {
    let host = Host::new(host_discs());
    let total = host.total_size();
    let log = ProgressLog::default();
    let mut compressor = Compressor::new(&host).unwrap();
    assert_eq!(
        *host.sizes.lock().unwrap(),
        ["one.bin", "two (data).bin", "two (audio).bin"]
    );
    compressor.log_progress_to(&log);

    let mut classified = false;
    for hash_type in [HASH_TYPE_XXH3_64, HASH_TYPE_XXH3_128] {
        for storage in STORAGES {
            let case = format!("hash type {hash_type}, storage {storage}");
            assert_eq!(
                compressor.chunk(chunk_options(hash_type, storage)),
                SsStatus::Ok,
                "{case}"
            );
            let unique = compressor.unique_size().unwrap();
            // The two discs share their data.
            assert!(
                unique > 0 && unique < total,
                "{case}: {unique} of {total}"
            );
            assert_eq!(compressor.verify(), SsStatus::Ok, "{case}");

            let reports = std::mem::take(&mut *log.reports.lock().unwrap());
            for stage in [SsStage::Chunking, SsStage::Verifying] {
                assert_stage_counts_up(&reports, stage, total);
            }
            // Only the first chunking classifies the sectors. The others
            // reuse that, whatever their hash type and storage.
            if classified {
                assert!(
                    reports
                        .iter()
                        .all(|report| report.stage != SsStage::Classifying),
                    "{case}"
                );
            } else {
                assert_stage_counts_up(&reports, SsStage::Classifying, total);
                classified = true;
            }
        }
    }
}

/// The total the first report of `stage` gives.
fn stage_total(reports: &[SsProgress], stage: SsStage) -> u64 {
    reports
        .iter()
        .find(|report| report.stage == stage)
        .map_or(0, |report| report.total)
}

/// Compressing reports the audio, then the dictionary, the chunks and the
/// metadata. The compressors only check for a stop when they fetch, so the
/// writes check too: a progress callback that cancels at the second data
/// chunk's report stops the write after it, and no report follows.
#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn compressing_reports_its_stages_and_stops_at_the_next_chunk() {
    let host = Host::new(host_discs());
    let memory = chunk_options(HASH_TYPE_XXH3_64, SS_STORAGE_MEMORY);

    let log = ProgressLog::default();
    let mut compressor = Compressor::new(&host).unwrap();
    assert_eq!(compressor.chunk(memory), SsStatus::Ok);
    compressor.log_progress_to(&log);
    compressor.compress_with(compress_options()).unwrap();
    let reports = log.reports.lock().unwrap().clone();
    let stages: Vec<SsStage> =
        reports.iter().map(|report| report.stage).collect();
    assert_eq!(stages.first(), Some(&SsStage::CompressingAudio), "{stages:?}");
    assert!(stages.contains(&SsStage::TrainingDictionary), "{stages:?}");
    assert_eq!(stages.last(), Some(&SsStage::Finalizing), "{stages:?}");
    // Each disc's audio is one block, and the discs don't share it.
    assert_eq!(stage_total(&reports, SsStage::CompressingAudio), 2);
    assert_stage_counts_up(&reports, SsStage::CompressingAudio, 2);
    let chunks = stage_total(&reports, SsStage::Compressing);
    assert!(chunks > 1, "{chunks} chunks");
    assert_stage_counts_up(&reports, SsStage::Compressing, chunks);

    /*Reports 0 to 6: the audio's start and its two blocks, training the
    dictionary, then 0, 1 and 2 chunks compressed. The data compressor
    fetches the first chunk alone, to learn its size, and the rest together
    after it's written, so a stop after the second chunk is past the last
    fetch.*/
    let cancelled = SsCallbackStatus::Cancelled as i32;
    let log =
        ProgressLog { stop_at: Some((6, cancelled)), ..ProgressLog::default() };
    let mut compressor = Compressor::new(&host).unwrap();
    assert_eq!(compressor.chunk(memory), SsStatus::Ok);
    compressor.log_progress_to(&log);
    let mut sink = Sink::default();
    assert_eq!(
        compressor.compress_to(compress_options(), &mut sink),
        Err(SsStatus::Cancelled)
    );
    // Two audio blocks and two chunks.
    assert_eq!(sink.writes, 4);
    let reports = log.reports.lock().unwrap().clone();
    assert_eq!(reports.len(), 7, "{reports:?}");
    assert_eq!((reports[6].stage, reports[6].done), (SsStage::Compressing, 2));
}

#[test]
fn a_failing_or_cancelling_callback_stops_the_compressor_with_its_status() {
    let source = chunk_options(HASH_TYPE_XXH3_64, SS_STORAGE_SOURCE);
    let host = Host::new(host_discs());
    let mut compressor = Compressor::new(&host).unwrap();
    assert_eq!(compressor.chunk(source), SsStatus::Ok);
    let chunking_reads = host.reads.load(Ordering::SeqCst);
    drop(compressor);

    for (respond, expected) in [
        (SsCallbackStatus::Cancelled as i32, SsStatus::Cancelled),
        (7, SsStatus::CallbackError),
    ] {
        // The size callback, for the second file.
        let host = Host {
            fail_size_at: Some((1, respond)),
            ..Host::new(host_discs())
        };
        assert_eq!(
            Compressor::new(&host).err(),
            Some(expected),
            "size {respond}"
        );

        // The read callback, while chunking: the compressor is left
        // without chunks.
        let host = Host {
            fail_read_at: Some((0, respond)),
            ..Host::new(host_discs())
        };
        let mut compressor = Compressor::new(&host).unwrap();
        assert_eq!(
            compressor.chunk(source),
            expected,
            "chunking, read {respond}"
        );
        assert_eq!(compressor.verify(), SsStatus::OutOfOrder, "read {respond}");

        // The read callback, while verifying from source: the chunks stay.
        let host = Host {
            fail_read_at: Some((chunking_reads, respond)),
            ..Host::new(host_discs())
        };
        let mut compressor = Compressor::new(&host).unwrap();
        assert_eq!(compressor.chunk(source), SsStatus::Ok);
        assert_eq!(compressor.verify(), expected, "verifying, read {respond}");
        assert!(compressor.unique_size().is_ok(), "read {respond}");

        // The progress callback, in memory: at its first report, and once
        // a disc has been read.
        let host = Host::new(host_discs());
        let memory = chunk_options(HASH_TYPE_XXH3_64, SS_STORAGE_MEMORY);
        let logs = [0, 3].map(|at| ProgressLog {
            stop_at: Some((at, respond)),
            ..ProgressLog::default()
        });
        let mut compressor = Compressor::new(&host).unwrap();
        for (log, at) in logs.iter().zip([0, 3]) {
            compressor.log_progress_to(log);
            assert_eq!(
                compressor.chunk(memory),
                expected,
                "progress {respond} at {at}"
            );
            assert_eq!(
                compressor.verify(),
                SsStatus::OutOfOrder,
                "progress {respond} at {at}"
            );
        }
    }
}

/// `ssmd_compressor_new` with null pointers and bad discs.
fn assert_bad_input_is_refused(host: &Host) {
    let c_discs = host.c_discs();
    let user_data: *mut c_void = ptr::from_ref(host).cast_mut().cast();
    let mut out = ptr::null_mut();
    let new = |discs: *const SsmdDiscInput,
               count,
               size,
               read,
               out: *mut *mut SsmdCompressor| {
        // SAFETY: each case passes `count` discs at `discs` or null, and a
        // local or null for `out`; none of them succeeds.
        unsafe { ssmd_compressor_new(discs, count, size, read, user_data, out) }
    };
    let (size, read) = (Some(file_size as _), Some(read_file as _));
    for (status, case) in [
        (new(ptr::null(), 1, size, read, &raw mut out), "null discs"),
        (new(c_discs.as_ptr(), 2, size, read, ptr::null_mut()), "null out"),
        (new(c_discs.as_ptr(), 2, None, read, &raw mut out), "null size"),
        (new(c_discs.as_ptr(), 2, size, None, &raw mut out), "null read"),
    ] {
        assert_eq!(status, SsStatus::NullArgument, "{case}");
    }

    // Each case changes the second disc.
    let not_utf8 = c"caf\xe9";
    let bad_sheet = c"TRACK 01 AUDIO\n";
    let cases = [
        (
            SsmdDiscInput { name: ptr::null(), ..c_discs[1] },
            SsStatus::NullArgument,
        ),
        (
            SsmdDiscInput { cue_sheet: ptr::null(), ..c_discs[1] },
            SsStatus::NullArgument,
        ),
        (
            SsmdDiscInput { name: not_utf8.as_ptr(), ..c_discs[1] },
            SsStatus::InvalidName,
        ),
        (
            SsmdDiscInput { name: c"dir/two".as_ptr(), ..c_discs[1] },
            SsStatus::InvalidName,
        ),
        (
            SsmdDiscInput { name: c"ONE".as_ptr(), ..c_discs[1] },
            SsStatus::InvalidName,
        ),
        (
            SsmdDiscInput { cue_sheet: bad_sheet.as_ptr(), ..c_discs[1] },
            SsStatus::InvalidCueSheet,
        ),
    ];
    for (disc, expected) in cases {
        let discs = [c_discs[0], disc];
        assert_eq!(
            new(discs.as_ptr(), 2, size, read, &raw mut out),
            expected,
            "{disc:?}"
        );
    }
    assert!(out.is_null());

    // A file that isn't a whole number of sectors.
    let mut short = host_discs();
    short[1].files[1].truncate(SECTOR + 100);
    let short_host = Host::new(short);
    assert_eq!(
        Compressor::new(&short_host).err(),
        Some(SsStatus::InvalidArgument)
    );
}

/// The calls on a new `compressor` before it has chunks, then with bad
/// options. Leaves it with chunks.
fn assert_bad_calls_are_refused(compressor: &mut Compressor<'_>) {
    assert_eq!(compressor.unique_size(), Err(SsStatus::OutOfOrder));
    assert_eq!(compressor.test_compression(4096), Err(SsStatus::OutOfOrder));
    assert_eq!(compressor.verify(), SsStatus::OutOfOrder);
    assert_eq!(
        compressor.compress_with(compress_options()),
        Err(SsStatus::OutOfOrder)
    );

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
    assert_eq!(
        compressor.test_compression(MAX_DICTIONARY_SIZE + 1),
        Err(SsStatus::InvalidArgument)
    );
    let bad_compress = [
        SsCompressOptions {
            dictionary_size: MAX_DICTIONARY_SIZE + 1,
            ..compress_options()
        },
        SsCompressOptions {
            dictionary_training: SS_DICTIONARY_FULL + 1,
            ..compress_options()
        },
    ];
    for options in bad_compress {
        assert_eq!(
            compressor.compress_with(options),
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
    let mut size_out = 0_u64;
    let mut compressed =
        SsCompressed { prefix: ptr::null(), prefix_len: 0, dictionary_size: 0 };
    let handle = compressor.compressor;
    let options = compress_options();
    // Each call passes one null where a pointer is needed, which the
    // library must refuse before using anything else.
    let statuses = [
        // SAFETY: a null compressor.
        unsafe { ssmd_compressor_set_progress(null, None, ptr::null_mut()) },
        // SAFETY: a null compressor.
        unsafe { ssmd_compressor_chunk(null, chunk) },
        // SAFETY: a null compressor; `size_out` is a local.
        unsafe { ssmd_compressor_unique_size(null, &raw mut size_out) },
        // SAFETY: a null `out_size`; the compressor is live.
        unsafe { ssmd_compressor_unique_size(handle, ptr::null_mut()) },
        // SAFETY: a null compressor; `size_out` is a local.
        unsafe {
            ssmd_compressor_test_compression(
                null,
                3,
                4096,
                1,
                &raw mut size_out,
            )
        },
        // SAFETY: a null `out_size`, refused before the compressor is used;
        // the compressor is live and used by this thread only.
        unsafe {
            ssmd_compressor_test_compression(
                handle,
                3,
                4096,
                1,
                ptr::null_mut(),
            )
        },
        // SAFETY: a null compressor.
        unsafe { ssmd_compressor_verify(null, 1) },
        // SAFETY: a null compressor, refused before `collect` is called;
        // `compressed` is a local.
        unsafe {
            ssmd_compressor_compress(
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
            ssmd_compressor_compress(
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
            ssmd_compressor_compress(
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
    assert!(compressor.unique_size().is_ok(), "the null calls left the chunks");

    // SAFETY: freeing null does nothing.
    unsafe { ssmd_compressor_free(ptr::null_mut()) };
}

/// One test, so that the CUE patterns are compiled and the discs chunked
/// once (see the top of this file).
#[test]
fn the_compressor_refuses_null_pointers_bad_discs_and_calls_out_of_order() {
    let host = Host::new(host_discs());
    assert_bad_input_is_refused(&host);
    let mut compressor = Compressor::new(&host).unwrap();
    assert_bad_calls_are_refused(&mut compressor);
    assert_null_pointers_are_refused(&mut compressor);
}
