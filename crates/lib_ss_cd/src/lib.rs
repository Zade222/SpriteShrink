//! Builds and reads Sprite Shrink's SSMD archives of CD and GD-ROM disc
//! images: it parses CUE sheets, sorts each sector into audio, data or an
//! exception, stores audio as FLAC and data as deduplicated chunks, and
//! rebuilds the original sectors on extraction.
//!
//! The library does no file I/O. The application opens, reads and writes
//! files, and passes the library bytes, size callbacks and read callbacks
//! for stored data. To compress, it parses each CUE sheet
//! with [`parse_cue_sheet`] and gives [`chunk_discs`] the size of each file
//! the sheet names and one callback that reads them. Operating systems
//! differ in how files are opened, locked and read, and a host such as an
//! emulator may not read from files at all.
//!
//! Some of the types stored in an archive implement `bitcode`'s `Encode`
//! and `Decode`. That is how the archive is written, not part of this
//! library's stable interface: a `bitcode` update can change it.
//!
//! C hosts extract discs through the [`ffi`] module, declared in the
//! `sprite_shrink_cd.h` header the build writes next to the library.

/// `writeln!` ending the line with CRLF, the line ending CUE sheets use:
/// CDRWIN, which the format comes from, and Redump write it.
macro_rules! cue_line {
    ($dst:expr, $($arg:tt)*) => {
        write!($dst, "{}\r\n", format_args!($($arg)*))
    };
}

mod analyze;
pub use analyze::{
    FileSizeProvider, analyze_cue_sheets, resolve_file_sector_counts,
};
/// Only for fuzz targets, which `cargo fuzz` builds with `--cfg fuzzing`.
#[cfg(fuzzing)]
pub use analyze::analyze_data_sector;

mod compress;
pub use compress::{
    AnalysedAndChunked, AnalysedDiscs, ChunkedDiscs, DiscInput,
    OriginalFilesProblem, SsmdProgress, analyse_and_chunk_discs, analyse_discs,
    chunk_discs, parse_cue_sheet, original_files_problem,
};

mod cue_gen;
pub use cue_gen::{
    TrackSplitProblem, generate_cue_string, generate_split_cue_string,
    track_files,
};

mod cue_parser;

mod decode;
pub use decode::{parse_ssmd_format_data, parse_ssmd_prefix, parse_ssmd_toc};

mod manifest_check;

mod disc_reader;
pub use disc_reader::{SECTOR_LEN, DiscReconstructor};

mod ecc;

pub mod ffi;

mod encode;
pub use encode::{SSMDPrefix, build_ssmd_prefix};

mod flac;
pub use flac::{compress_audio_block, decompress_flac_block};

mod lib_error_handling;
pub use lib_error_handling::SpriteShrinkCDError;

mod lib_structs;
pub use lib_structs::{
    MAX_AUDIO_BLOCK_SECTORS, MAX_DISC_FILES, MAX_DISC_SECTORS, NO_COLLECTION,
    SSMD_UID, ContentBlock, CueAnalysisResult, CueFile, CueSheet,
    DataChunkLayout, DiscArea, DiscFile, DiscIndex, DiscManifest, DiscTrack,
    ExceptionRegistry, ExceptionTable, MsfTime, ParsedSSMD, RleSectorMap,
    SSMDFormatData, SSMDIndices, SSMDSectionLengths, SSMDTocEntry, SectorMap,
    SectorMapResult, SectorType, SubHeaderEntry, SubheaderRegistry,
    SubheaderTable, Track, TrackIndex, TrackSession, TrackType,
};

mod mapper;
pub use mapper::{
    SectorDataProvider, analyze_and_map_disc, disc_files, rle_encode_map,
};

mod reconstruction;
pub use reconstruction::{
    expand_exception_index, expand_sector_map, expand_subheader_map,
    rebuild_sector_bitwise, rebuild_sector_simd, verify_disc_integrity,
    write_disc,
};

mod stream;
pub use stream::{SectorRegionStream, UserDataStream};

mod util;
