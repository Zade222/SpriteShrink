//! Reading single sectors of a stored disc with [`DiscReconstructor`], as
//! an emulator streams a disc.
//!
//! The disc is generated: a Mode 2 Form 1 data track of 280,000 sectors and
//! an audio track of 20,000, about the length of a full CD. Its data stream
//! is cut into 2000-byte chunks, near the CLI's default chunk size of 2 KiB
//! and not a divisor of a sector's 2048 bytes, so some sectors need two.
//!
//! - `sequential`: 512 data sectors in order from the middle of the track.
//! - `random`: 256 data sectors spread over the track in a fixed order.
//! - `audio`: 256 audio sectors in order.
//!
//! Before the timings, the bench prints how much heap a reader holds once
//! it's open, counted by the global allocator.
//!
//! `SSMD_BENCH_ARCHIVE=<path>` reads a disc of a real archive instead, the
//! first one unless `SSMD_BENCH_DISC=<index>` names another. The whole file
//! is read into memory, so this is for a desktop only.
//!
//! ```text
//! cargo bench -p sprite_shrink_cd --bench sector_reads -- --save-baseline before
//! cargo bench -p sprite_shrink_cd --bench sector_reads -- --baseline before
//! ```

use std::{
    alloc::{GlobalAlloc, Layout, System},
    env,
    fmt::Display,
    fs,
    hash::Hash,
    hint::black_box,
    io,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

use criterion::{
    BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
};
use sprite_shrink::{
    ChunkLocation, ChunkMap, FileHeader, HASH_TYPE_XXH3_128, HASH_TYPE_XXH3_64,
    Hashable, parse_file_header,
};
use sprite_shrink_cd::{
    ContentBlock, DataChunkLayout, DiscManifest, DiscReconstructor,
    ExceptionRegistry, FileSizeProvider, SSMDIndices, SectorDataProvider,
    SectorType, SubheaderRegistry, analyze_and_map_disc, analyze_cue_sheets,
    compress_audio_block, disc_files, parse_ssmd_prefix, rebuild_sector_simd,
    resolve_file_sector_counts, rle_encode_map,
};

const SECTOR: usize = 2352;
const FORM1_DATA: usize = 2048;
const DATA_SECTORS: u32 = 280_000;
const AUDIO_SECTORS: u32 = 20_000;
const DATA_CHUNK_LEN: usize = 2000;
const AUDIO_BLOCK_SECTORS: u32 = 16;
/// The sector a disc's first sector is numbered as in its headers.
const LEAD_IN: u32 = 150;
const FORM1_SUBHEADER: [u8; 8] = [1, 0, 0x08, 0, 1, 0, 0x08, 0];

const SEQUENTIAL_READS: u32 = 512;
const RANDOM_READS: u32 = 256;
const AUDIO_READS: u32 = 256;

/// The system allocator, counting the bytes allocated and not yet freed.
///
/// Not tested under Miri, as other `unsafe` code is: Miri can't run this
/// benchmark, whose data chunks are decoded by zstd, which is C. Each
/// method only forwards to `System` and adds to a counter, and the
/// benchmark isn't part of the library.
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

/// Fixed-seed xorshift, so every run and every commit sees the same disc.
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// A Form 1 sector's user data: its number, then bytes that compress about
/// as well as game data does and differ from sector to sector.
fn user_data(index: u32) -> [u8; FORM1_DATA] {
    let mut rng = XorShift((u64::from(index) * 0x9E37_79B9_7F4A_7C15) | 1);
    let mut data = [0; FORM1_DATA];
    data[..4].copy_from_slice(&index.to_le_bytes());
    for byte in &mut data[4..] {
        *byte = (rng.next() & 0x0F) as u8;
    }
    data
}

/// A quiet audio sector, which FLAC stores small.
fn audio(index: u32) -> [u8; SECTOR] {
    let mut rng = XorShift((u64::from(index) * 0xD1B5_4A32_D192_ED03) | 1);
    let mut sector = [0; SECTOR];
    for sample in sector.as_chunks_mut::<2>().0 {
        *sample = ((rng.next() % 64) as i16 - 32).to_le_bytes();
    }
    sector
}

fn sector(index: u32) -> [u8; SECTOR] {
    if index < DATA_SECTORS {
        rebuild_sector_simd(
            &user_data(index),
            &FORM1_SUBHEADER,
            SectorType::Mode2Form1,
            index + LEAD_IN,
            None,
        )
        .expect("a Form 1 sector rebuilds")
    } else {
        audio(index)
    }
}

struct Generated;

impl SectorDataProvider for Generated {
    fn read_sector(&mut self, sector_index: u32) -> io::Result<[u8; SECTOR]> {
        Ok(sector(sector_index))
    }
}

struct BinSize(u64);

impl FileSizeProvider for BinSize {
    fn get_file_size_bytes(&self, _filename: &str) -> io::Result<u64> {
        Ok(self.0)
    }
}

/// One disc of an archive, with what reading it back needs.
struct Disc<H> {
    manifest: DiscManifest<H>,
    indices: SSMDIndices<H>,
    dictionary: Vec<u8>,
    stored: Vec<u8>,
    exception_blob: Vec<u8>,
    subheader_table: Vec<[u8; 8]>,
}

impl<H: Hashable + Display + Copy + Eq> Disc<H> {
    /// Opens a reader of the disc, reading stored data from `stored`.
    fn reader(
        &self,
    ) -> DiscReconstructor<
        '_,
        H,
        impl Fn(ChunkLocation) -> io::Result<Vec<u8>> + '_,
        io::Error,
    > {
        let read_stored = |location: ChunkLocation| {
            usize::try_from(location.offset)
                .ok()
                .and_then(|start| {
                    self.stored.get(
                        start
                            ..start.checked_add(
                                location.compressed_length as usize,
                            )?,
                    )
                })
                .map(<[u8]>::to_vec)
                .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))
        };
        DiscReconstructor::new(
            &self.manifest,
            &self.indices,
            &self.dictionary,
            read_stored,
            &self.exception_blob,
            &self.subheader_table,
        )
        .expect("the disc opens")
    }
}

fn store(stored: &mut Vec<u8>, compressed: &[u8]) -> ChunkLocation {
    let location = ChunkLocation {
        offset: stored.len() as u64,
        compressed_length: u32::try_from(compressed.len())
            .expect("a chunk is small"),
    };
    stored.extend_from_slice(compressed);
    location
}

/// Stores the generated disc as the CLI would, without a dictionary.
fn generated_disc() -> Disc<u64> {
    let total = DATA_SECTORS + AUDIO_SECTORS;
    let bin_len = u64::from(total) * SECTOR as u64;
    let cue = format!(
        "FILE \"disc.bin\" BINARY\r\n  TRACK 01 MODE2/2352\r\n    INDEX 01 00:00:00\r\n  \
         TRACK 02 AUDIO\r\n    INDEX 01 {:02}:{:02}:{:02}\r\n",
        DATA_SECTORS / 75 / 60,
        DATA_SECTORS / 75 % 60,
        DATA_SECTORS % 75,
    );
    let sheets = [(Path::new("disc.cue").to_path_buf(), cue)];
    let sheet = analyze_cue_sheets(&sheets, |_: &Path| Ok(bin_len))
        .expect("the sheet parses")
        .cue_sheets
        .remove(0);
    let sector_counts = resolve_file_sector_counts(&sheet, &BinSize(bin_len))
        .expect("the file fits the sheet");

    let subheaders = SubheaderRegistry::default();
    let exceptions = ExceptionRegistry::default();
    let mut mapped = analyze_and_map_disc(
        &sheet,
        &sector_counts,
        &mut Generated,
        &subheaders,
        &exceptions,
    )
    .expect("the disc maps");
    let subheader_table = subheaders.sorted_table().expect("few subheaders");
    let exception_table = exceptions.sorted_table().expect("no exceptions");
    subheader_table.renumber(&mut mapped.subheader_index).expect("registered");
    exception_table.renumber(&mut mapped.exception_index).expect("registered");

    let mut stored = Vec::new();
    let mut chunk_index = ChunkMap::default();
    let mut data_stream_layout = Vec::new();
    let mut data_stream = Vec::with_capacity(DATA_CHUNK_LEN + FORM1_DATA);
    let mut push_chunk = |stored: &mut Vec<u8>, chunk: &[u8]| {
        let hash = u64::from_bytes_with_seed(chunk);
        chunk_index.entry(hash).or_insert_with(|| {
            store(
                stored,
                &zstd::bulk::compress(chunk, 3).expect("zstd compresses"),
            )
        });
        data_stream_layout.push(DataChunkLayout {
            hash,
            uncomp_len: u32::try_from(chunk.len()).expect("a chunk is small"),
        });
    };
    for index in 0..DATA_SECTORS {
        data_stream.extend_from_slice(&user_data(index));
        while data_stream.len() >= DATA_CHUNK_LEN {
            let chunk: Vec<u8> = data_stream.drain(..DATA_CHUNK_LEN).collect();
            push_chunk(&mut stored, &chunk);
        }
    }
    if !data_stream.is_empty() {
        push_chunk(&mut stored, &data_stream);
    }

    let mut audio_block_index = ChunkMap::default();
    let mut audio_block_map = Vec::new();
    for start in (DATA_SECTORS..total).step_by(AUDIO_BLOCK_SECTORS as usize) {
        let sector_count = AUDIO_BLOCK_SECTORS.min(total - start);
        let block: Vec<u8> =
            (start..start + sector_count).flat_map(audio).collect();
        let hash = u64::from_bytes_with_seed(&block);
        audio_block_index.entry(hash).or_insert_with(|| {
            store(
                &mut stored,
                &compress_audio_block(&block, false).expect("FLAC encodes"),
            )
        });
        audio_block_map.push(ContentBlock {
            start_sector: start,
            sector_count,
            content_hash: hash,
            sector_type: SectorType::Audio,
        });
    }

    Disc {
        manifest: DiscManifest {
            files: disc_files(&sheet, &sector_counts).expect("the files fit"),
            lba_map: mapped.lba_map,
            rle_sector_map: rle_encode_map(&mapped.sector_map),
            audio_block_map,
            data_stream_layout,
            subheader_index: mapped.subheader_index,
            disc_exception_index: mapped.exception_index,
            integrity_hash: 0,
        },
        indices: SSMDIndices {
            chunk_index,
            audio_block_index,
            exception_index: exception_table.index,
        },
        dictionary: Vec::new(),
        stored,
        exception_blob: exception_table.blob,
        subheader_table: subheader_table.entries,
    }
}

/// Disc `disc` of the archive at `path`, with the archive's bytes as its
/// stored data, which the chunk indexes point into.
fn archived_disc<H>(bytes: Vec<u8>, disc: usize) -> Disc<H>
where
    for<'de> H: Eq + Hash + bitcode::Decode<'de>,
{
    let mut parsed =
        parse_ssmd_prefix::<H>(&bytes).expect("the archive parses");
    assert!(
        disc < parsed.disc_manifests.len(),
        "the archive has no disc {disc}"
    );
    Disc {
        manifest: parsed.disc_manifests.swap_remove(disc),
        indices: parsed.indices,
        dictionary: parsed.data_dictionary,
        stored: bytes,
        exception_blob: parsed.exception_blob,
        subheader_table: parsed.subheader_table,
    }
}

/// The first sector and length of the longest run of sectors whose type
/// `wanted` accepts.
fn longest_run(
    manifest: &DiscManifest<impl Sized>,
    wanted: fn(SectorType) -> bool,
) -> (u32, u32) {
    let mut start = 0;
    let mut best = (0, 0);
    let mut current: Option<(u32, u32)> = None;
    for &(run_len, sector_type) in &manifest.rle_sector_map.runs {
        if wanted(sector_type) {
            let (first, len) = current.unwrap_or((start, 0));
            current = Some((first, len + run_len));
            if len + run_len > best.1 {
                best = (first, len + run_len);
            }
        } else {
            current = None;
        }
        start += run_len;
    }
    best
}

fn is_audio(sector_type: SectorType) -> bool {
    matches!(sector_type, SectorType::Audio | SectorType::PregapAudio)
}

fn is_data(sector_type: SectorType) -> bool {
    matches!(
        sector_type,
        SectorType::Mode1 | SectorType::Mode2Form1 | SectorType::Mode2Form2
    )
}

fn bench_disc<H>(c: &mut Criterion, disc: &Disc<H>)
where
    H: Hashable + Display + Copy + Eq,
{
    let before = LIVE_BYTES.load(Ordering::Relaxed);
    let mut reader = disc.reader();
    let held = LIVE_BYTES.load(Ordering::Relaxed).saturating_sub(before);
    let sectors: u32 =
        disc.manifest.rle_sector_map.runs.iter().map(|run| run.0).sum();
    eprintln!(
        "disc: {sectors} sectors, {} chunk records, {} audio blocks; \
         an open reader holds {held} bytes ({} per sector)",
        disc.manifest.data_stream_layout.len(),
        disc.manifest.audio_block_map.len(),
        held / sectors.max(1) as usize,
    );

    let (data_start, data_len) = longest_run(&disc.manifest, is_data);
    let (audio_start, audio_len) = longest_run(&disc.manifest, is_audio);

    let mut group = c.benchmark_group("sector_reads");
    group.sample_size(10);

    group.bench_function("open", |b| b.iter(|| black_box(disc.reader())));

    let mut cases = Vec::new();
    if data_len > 0 {
        let first = data_start + data_len.saturating_sub(SEQUENTIAL_READS) / 2;
        let count = SEQUENTIAL_READS.min(data_len);
        cases.push(("sequential", (first..first + count).collect::<Vec<_>>()));

        // A step coprime with the run's length reaches every part of it.
        let mut step = data_len / 3 + 1;
        while gcd(step, data_len) != 1 {
            step += 1;
        }
        cases.push((
            "random",
            (0..RANDOM_READS.min(data_len))
                .map(|i| {
                    let along =
                        u64::from(i) * u64::from(step) % u64::from(data_len);
                    data_start
                        + u32::try_from(along).expect("below the run's length")
                })
                .collect(),
        ));
    }
    if audio_len > 0 {
        let count = AUDIO_READS.min(audio_len);
        cases.push(("audio", (audio_start..audio_start + count).collect()));
    }

    for (name, indexes) in &cases {
        group.throughput(Throughput::Elements(indexes.len() as u64));
        group.bench_with_input(
            BenchmarkId::from_parameter(name),
            indexes,
            |b, indexes| {
                b.iter(|| {
                    for &index in indexes {
                        black_box(
                            reader
                                .get_sector_data(index)
                                .expect("the sector reads"),
                        );
                    }
                });
            },
        );
    }
    group.finish();
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn bench_sector_reads(c: &mut Criterion) {
    let Some(path) = env::var_os("SSMD_BENCH_ARCHIVE") else {
        let disc = generated_disc();
        // The reader must give back what was stored before its speed counts.
        let mut reader = disc.reader();
        for index in [
            0,
            1,
            DATA_SECTORS / 2,
            DATA_SECTORS - 1,
            DATA_SECTORS,
            DATA_SECTORS + 17,
        ] {
            let read = reader.get_sector_data(index).expect("the sector reads");
            assert!(read == sector(index), "sector {index} read back wrong");
        }
        drop(reader);
        bench_disc(c, &disc);
        return;
    };

    let bytes = fs::read(&path).expect("the archive reads");
    let disc_index = env::var("SSMD_BENCH_DISC")
        .map_or(0, |value| value.parse().expect("SSMD_BENCH_DISC is a number"));
    let header = bytes
        .get(..FileHeader::HEADER_SIZE as usize)
        .and_then(|header| parse_file_header(header).ok())
        .expect("the header parses");
    match header.hash_type {
        HASH_TYPE_XXH3_64 => {
            bench_disc(c, &archived_disc::<u64>(bytes, disc_index));
        }
        HASH_TYPE_XXH3_128 => {
            bench_disc(c, &archived_disc::<u128>(bytes, disc_index));
        }
        other => eprintln!("unknown hash type {other}"),
    }
}

criterion_group!(benches, bench_sector_reads);
criterion_main!(benches);
