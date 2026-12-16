//! Builds an SSMC archive with the public API and reads every file back,
//! the way a host would.
//!
//! Writing goes through `chunk_files`, as the CLI's default mode does, so
//! this covers the code that produces real archives, without touching the
//! filesystem.

use std::{fmt::Display, sync::Arc};

use bitcode::{Decode, Encode};
use serde::Deserialize;
use sprite_shrink::{
    HASH_TYPE_XXH3_64, HASH_TYPE_XXH3_128, MAX_CHUNK_LEN, ChunkOptions,
    ChunkStorage, CompressOptions, DictionaryTraining, FileHeader, Hashable,
    InputFile, ParsedSSMC, SSMCFormatData, SpriteShrinkError, chunk_files,
    decompress_chunk, parse_file_header, parse_ssmc_format_data,
    parse_ssmc_prefix,
};
use proptest::{prelude::*, sample::Index};
use sprite_shrink_test_support::{XorShift, assert_bytes_eq, tiled_bytes};

/// Chunk sizes average 1 KiB, so each test file splits into dozens of
/// chunks.
const WINDOW_SIZE: u64 = 1024;
const DICTIONARY_SIZE: u64 = 4 * 1024;
const COMPRESSION_LEVEL: i32 = 3;
const WORKER_COUNT: usize = 2;

/// The bounds every hash type in these tests meets: what chunking,
/// serializing, compressing and parsing each require.
trait TestHash:
    Hashable
    + Display
    + Ord
    + Encode
    + for<'de> Decode<'de>
    + for<'de> Deserialize<'de>
{
}

impl<H> TestHash for H where
    H: Hashable
        + Display
        + Ord
        + Encode
        + for<'de> Decode<'de>
        + for<'de> Deserialize<'de>
{
}

/// A file to archive: its name and contents.
#[derive(Clone, Debug)]
struct FileData {
    file_name: String,
    file_data: Vec<u8>,
}

/// Builds the whole archive with `chunk_files`, keeping the chunks as
/// `storage` says, and checks every file rebuilds from them on the way: the
/// prefix, then the compressed data.
fn build_archive<H: TestHash>(
    files: &[FileData],
    hash_type: u8,
    storage: ChunkStorage,
) -> Vec<u8> {
    let data: Arc<Vec<Vec<u8>>> =
        Arc::new(files.iter().map(|file| file.file_data.clone()).collect());
    let inputs = files
        .iter()
        .map(|file| InputFile {
            name: file.file_name.clone(),
            size: file.file_data.len() as u64,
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
        storage,
    };
    let chunked =
        chunk_files::<H, _, _, _, _>(inputs, read, || false, options, |_| {})
            .unwrap();
    chunked.verify(WORKER_COUNT, |_| {}).unwrap();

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

/// How each hash type's archives keep their chunks while they're built, so
/// the generated sets run through both.
fn storage_for(hash_type: u8) -> ChunkStorage {
    if hash_type == HASH_TYPE_XXH3_64 {
        ChunkStorage::Memory
    } else {
        ChunkStorage::Source
    }
}

/// An opened archive: its bytes and the metadata parsed from its prefix.
struct Reader<H> {
    archive: Vec<u8>,
    parsed: ParsedSSMC<H>,
}

impl<H: TestHash> Reader<H> {
    /// Opens `archive` the way a host reading from disk would: the header,
    /// then the format data it points to, then exactly the prefix the format
    /// data says the metadata needs.
    fn open(archive: Vec<u8>) -> Self {
        let header_len = usize::try_from(FileHeader::HEADER_SIZE).unwrap();
        let header = parse_file_header(&archive[..header_len]).unwrap();

        let format_start = usize::try_from(header.format_data_offset).unwrap();
        let format_len = usize::try_from(SSMCFormatData::SIZE).unwrap();
        let format_data = parse_ssmc_format_data(
            &archive[format_start..format_start + format_len],
        )
        .unwrap();

        let prefix_end =
            usize::try_from(format_data.metadata_prefix_end()).unwrap();
        let parsed = parse_ssmc_prefix(&archive[..prefix_end]).unwrap();

        Self { archive, parsed }
    }

    /// Decompresses one chunk from the archive's data section. Some
    /// callers have only the hash, so the limit is the longest valid chunk;
    /// `assert_files_extract` checks each chunk's length.
    fn chunk(&self, hash: &H) -> Vec<u8> {
        let location = &self.parsed.chunk_index[hash];
        let start = usize::try_from(location.offset).unwrap();
        let end = start + usize::try_from(location.compressed_length).unwrap();
        decompress_chunk(
            &self.archive[start..end],
            &self.parsed.dictionary,
            MAX_CHUNK_LEN,
        )
        .unwrap()
    }
}

/// Returns the original contents of the file named `name`.
fn original<'a>(files: &'a [FileData], name: &str) -> &'a [u8] {
    &files.iter().find(|file| file.file_name == name).unwrap().file_data
}

fn open<H: TestHash>(files: &[FileData], hash_type: u8) -> Reader<H> {
    Reader::open(build_archive::<H>(files, hash_type, storage_for(hash_type)))
}

/// Checks that the header, TOC and manifests list `files`.
fn assert_archive_lists_files<H: TestHash>(
    files: &[FileData],
    reader: &Reader<H>,
    hash_type: u8,
) {
    let parsed = &reader.parsed;

    assert_eq!(parsed.header.hash_type, hash_type);
    assert_eq!(usize::try_from(parsed.header.file_count).unwrap(), files.len());
    assert_eq!(parsed.toc.len(), files.len());
    assert_eq!(parsed.manifests.len(), files.len());

    for (entry, manifest) in parsed.toc.iter().zip(&parsed.manifests) {
        let data = original(files, &entry.filename);
        assert_eq!(
            entry.uncompressed_size,
            data.len() as u64,
            "{}",
            entry.filename
        );
        assert_eq!(
            usize::try_from(manifest.manifest().chunk_count).unwrap(),
            manifest.manifest().chunk_metadata.len(),
            "{}",
            entry.filename
        );
    }
}

/// Checks that every file rebuilt from its manifest's chunks equals the
/// original.
fn assert_files_extract<H: TestHash>(files: &[FileData], reader: &Reader<H>) {
    let parsed = &reader.parsed;
    for (entry, manifest) in parsed.toc.iter().zip(&parsed.manifests) {
        let mut rebuilt = Vec::new();
        for meta in &manifest.manifest().chunk_metadata {
            let chunk = reader.chunk(&meta.hash);
            assert_eq!(
                chunk.len(),
                usize::try_from(meta.length).unwrap(),
                "{}",
                entry.filename
            );
            assert_eq!(
                usize::try_from(meta.offset).unwrap(),
                rebuilt.len(),
                "{}",
                entry.filename
            );
            rebuilt.extend(chunk);
        }
        assert_bytes_eq(
            &rebuilt,
            original(files, &entry.filename),
            &entry.filename,
        );
    }
}

/// Byte ranges to seek, as `(offset, length)`: the edges of the file, every
/// chunk boundary, and pseudo-random ranges.
fn seek_ranges(len: u64, boundaries: &[u64], seed: u64) -> Vec<(u64, u64)> {
    let mut ranges = vec![(0, len), (0, 0), (0, 1), (len - 1, 1), (len, 0)];

    // Two bytes either side of each boundary, so the read spans two chunks.
    ranges.extend(boundaries.iter().map(|&boundary| (boundary - 1, 2)));

    let mut rng = XorShift::new(seed);
    for _ in 0..32 {
        let offset = rng.next_u64() % len;
        let length = rng.next_u64() % (len - offset + 1);
        ranges.push((offset, length));
    }
    ranges
}

/// Checks that seeking into each file through `seek_chunks` reads the
/// original bytes. `seed` must not be zero.
fn assert_seeks_match<H: TestHash>(
    files: &[FileData],
    reader: &Reader<H>,
    seed: u64,
) {
    // Xorshift never returns 0 from a nonzero seed, so every file's seed is
    // usable too.
    let mut seeds = XorShift::new(seed);
    let parsed = &reader.parsed;
    for (entry, manifest) in parsed.toc.iter().zip(&parsed.manifests) {
        let data = original(files, &entry.filename);
        let boundaries: Vec<u64> = manifest
            .manifest()
            .chunk_metadata
            .iter()
            .skip(1)
            .map(|meta| meta.offset)
            .collect();

        let ranges =
            seek_ranges(data.len() as u64, &boundaries, seeds.next_u64());
        for (offset, length) in ranges {
            let mut read = Vec::new();
            for seek in manifest.seek_chunks(offset, length).unwrap() {
                let chunk = reader.chunk(&seek.hash);
                let start = usize::try_from(seek.start_offset).unwrap();
                let end = usize::try_from(seek.end_offset).unwrap();
                read.extend_from_slice(&chunk[start..end]);
            }

            let start = usize::try_from(offset).unwrap();
            let end = start + usize::try_from(length).unwrap();
            assert_bytes_eq(
                &read,
                &data[start..end],
                &format!("{}: {length} bytes at {offset}", entry.filename),
            );
        }
    }
}

const SMALL_SET_SEEK_SEED: u64 = 0x5EED_1001;

/// File sets with too few distinct chunks for zstd to train a dictionary
/// on, so the archive is built without one.
fn small_sets() -> Vec<(&'static str, Vec<FileData>)> {
    let file = |name: &str, file_data: Vec<u8>| FileData {
        file_name: name.to_string(),
        file_data,
    };

    // Code followed by 0xFF fill, like a cartridge ROM with unused space.
    // The fill becomes a few identical chunks, so 16 KiB holds little
    // distinct data.
    let mut padded = tiled_bytes(0x5EED_2001, 1024);
    padded.resize(16 * 1024, 0xFF);

    let copy = tiled_bytes(0x5EED_2002, 100);

    vec![
        (
            "one 4 KiB file",
            vec![file("small.bin", tiled_bytes(0x5EED_2003, 4096))],
        ),
        ("one 1-byte file", vec![file("byte.bin", vec![0x42])]),
        ("a padded 16 KiB ROM", vec![file("padded.bin", padded)]),
        (
            "three identical files",
            vec![
                file("a.bin", copy.clone()),
                file("b.bin", copy.clone()),
                file("c.bin", copy),
            ],
        ),
    ]
}

fn assert_small_sets_round_trip<H: TestHash>(hash_type: u8) {
    for (label, files) in small_sets() {
        let reader = open::<H>(&files, hash_type);
        assert!(
            reader.parsed.dictionary.is_empty(),
            "{label}: a dictionary was trained"
        );
        assert_eq!(reader.parsed.format_data.data_dictionary.length, 0);

        assert_archive_lists_files(&files, &reader, hash_type);
        assert_files_extract(&files, &reader);
        assert_seeks_match(&files, &reader, SMALL_SET_SEEK_SEED);
    }
}

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn u64_small_sets_round_trip_without_a_dictionary() {
    assert_small_sets_round_trip::<u64>(HASH_TYPE_XXH3_64);
}

#[test]
#[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
fn u128_small_sets_round_trip_without_a_dictionary() {
    assert_small_sets_round_trip::<u128>(HASH_TYPE_XXH3_128);
}

/// The largest generated base file. Bases from one byte up cover archives
/// with too little data to train a dictionary as well as ones with enough.
const MAX_BASE_LEN: usize = 96 * 1024;

/// How one extra file in a generated set relates to the base file.
#[derive(Clone, Debug)]
enum Extra {
    /// The base, cut short if `keep` is set, with patches written over it
    /// and `tail_len` new bytes appended. Without a cut, patches or tail it
    /// is an exact copy.
    Variant {
        keep: Option<Index>,
        patches: Vec<Patch>,
        tail_len: usize,
        tail_seed: u64,
    },
    /// Data unrelated to the base.
    Fresh { len: usize, seed: u64 },
}

/// New bytes written over part of a file.
#[derive(Clone, Debug)]
struct Patch {
    at: Index,
    len: usize,
    seed: u64,
}

/// A generated file set, kept as the choices that produce it so a failing
/// case prints as a few numbers rather than kilobytes of data.
#[derive(Clone, Debug)]
struct SetSpec {
    base_len: usize,
    base_seed: u64,
    extras: Vec<Extra>,
}

impl SetSpec {
    fn files(&self) -> Vec<FileData> {
        let base = tiled_bytes(self.base_seed, self.base_len);
        let extras = self.extras.iter().map(|extra| match extra {
            Extra::Variant { keep, patches, tail_len, tail_seed } => {
                let mut data = base.clone();
                if let Some(keep) = keep {
                    data.truncate(keep.index(base.len()) + 1);
                }
                for patch in patches {
                    let start = patch.at.index(data.len());
                    let end = (start + patch.len).min(data.len());
                    data.splice(
                        start..end,
                        tiled_bytes(patch.seed, end - start),
                    );
                }
                data.extend(tiled_bytes(*tail_seed, *tail_len));
                data
            }
            Extra::Fresh { len, seed } => tiled_bytes(*seed, *len),
        });

        std::iter::once(base.clone())
            .chain(extras)
            .enumerate()
            .map(|(index, file_data)| FileData {
                file_name: format!("file{index}.bin"),
                file_data,
            })
            .collect()
    }
}

/// Xorshift seeds, which must not be zero.
fn seed() -> impl Strategy<Value = u64> {
    1..=u64::MAX
}

fn patch() -> impl Strategy<Value = Patch> {
    (any::<Index>(), 1..=2048_usize, seed()).prop_map(|(at, len, seed)| Patch {
        at,
        len,
        seed,
    })
}

fn extra() -> impl Strategy<Value = Extra> {
    prop_oneof![
        (
            proptest::option::of(any::<Index>()),
            proptest::collection::vec(patch(), 0..4),
            0..=8192_usize,
            seed(),
        )
            .prop_map(|(keep, patches, tail_len, tail_seed)| {
                Extra::Variant { keep, patches, tail_len, tail_seed }
            }),
        (1..=8192_usize, seed())
            .prop_map(|(len, seed)| Extra::Fresh { len, seed }),
    ]
}

fn set_spec() -> impl Strategy<Value = SetSpec> {
    (1..=MAX_BASE_LEN, seed(), proptest::collection::vec(extra(), 0..=5))
        .prop_map(|(base_len, base_seed, extras)| SetSpec {
            base_len,
            base_seed,
            extras,
        })
}

/// Runs every round-trip check on the file set `spec` generates.
fn assert_round_trips<H: TestHash>(spec: &SetSpec, hash_type: u8, seed: u64) {
    let files = spec.files();
    let reader = open::<H>(&files, hash_type);
    assert_archive_lists_files(&files, &reader, hash_type);
    assert_files_extract(&files, &reader);
    assert_seeks_match(&files, &reader, seed);
}

/// 64 cases by default: each one builds and reads a whole archive, and
/// proptest's usual 256 take several seconds in a debug build.
/// `PROPTEST_CASES` still overrides it, for a longer run.
fn config() -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|cases| cases.parse().ok())
        .unwrap_or(64);
    ProptestConfig { cases, ..ProptestConfig::default() }
}

proptest! {
    #![proptest_config(config())]

    #[test]
    #[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
    fn u64_generated_sets_round_trip(spec in set_spec(), seed in seed()) {
        assert_round_trips::<u64>(&spec, HASH_TYPE_XXH3_64, seed);
    }

    #[test]
    #[cfg_attr(miri, ignore = "zstd is C code, which Miri can't run")]
    fn u128_generated_sets_round_trip(spec in set_spec(), seed in seed()) {
        assert_round_trips::<u128>(&spec, HASH_TYPE_XXH3_128, seed);
    }
}
