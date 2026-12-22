//! The status codes the C functions of both libraries return, and the
//! errors behind them.
//!
//! `sprite_shrink_cd` returns the same enums, so a host that uses both
//! handles one set of codes. Its header includes this crate's rather than
//! defining them again.

use thiserror::Error;

use crate::{
    archive::ArchiveError,
    lib_error_handling::{IsCancelled, SpriteShrinkError},
    parsing::ParsingError,
    processing::ProcessingError,
    serialization::SerializationError,
};

/// What a C function did. Every function but the free functions returns
/// one; each function's documentation lists the codes it can return.
///
/// cbindgen:rename-all=QualifiedScreamingSnakeCase
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
#[must_use]
pub enum SsStatus {
    /// It succeeded.
    Ok = 0,
    /// A pointer or callback that must not be null was null.
    NullArgument = -1,
    /// An argument's value can't be used: an array whose length doesn't
    /// match, no data to process, or a chunk the host didn't supply.
    InvalidArgument = -2,
    /// The bytes aren't an archive of this kind, or its metadata is
    /// damaged.
    InvalidArchive = -3,
    /// The archive's format version is one this library can't read.
    UnsupportedVersion = -4,
    /// The archive's chunks use a hash this library doesn't know.
    UnsupportedHashType = -5,
    /// The archive, or its metadata, is larger than the format or this
    /// platform can hold.
    ArchiveTooLarge = -6,
    /// A name isn't UTF-8 or can't be used as a file name, or two names are
    /// the same or differ only in case.
    InvalidName = -7,
    /// The stored data doesn't rebuild what was archived: a chunk or block
    /// failed to decode or to match its hash.
    DamagedData = -8,
    /// A host callback returned an error.
    CallbackError = -9,
    /// A host callback returned `SS_CALLBACK_STATUS_CANCELLED`.
    Cancelled = -10,
    /// A fault in this library, or a resource it needs, such as a thread,
    /// couldn't be had.
    InternalError = -11,
    /// There is no disc with that index.
    DiscOutOfRange = -12,
    /// There is no file with that index.
    FileOutOfRange = -13,
    /// The read runs past the end of the file or disc.
    ReadOutOfRange = -14,
    /// No longer returned. Format 2.0 archives, whose discs had no stored
    /// files, aren't read any more; the value stays reserved so the others
    /// keep theirs.
    NoFileLayout = -15,
    /// The disc is a GD-ROM or has sessions, so it can't be written as one
    /// file.
    SplitRequired = -16,
    /// The chunking window size is outside the supported range.
    InvalidWindowSize = -17,
    /// Training or loading the compression dictionary failed.
    DictionaryFailed = -18,
    /// Compressing a chunk failed.
    CompressionFailed = -19,
    /// The data compressed didn't verify against its source.
    VerificationFailed = -20,
    /// The call came at the wrong stage: a compressor must be chunked
    /// before it's tested, verified or compressed, and can't be chunked or
    /// compressed again once it has compressed.
    OutOfOrder = -21,
    /// A disc's CUE sheet can't be parsed, or doesn't fit the disc's
    /// files: a track with no `INDEX 01`, or more files than a disc holds.
    InvalidCueSheet = -22,
    /// The disc can't be cut into one file per track: its sessions share a
    /// file, a track's indices are out of order with its neighbours', a
    /// track number is used twice or isn't from 1 to 99, a file has
    /// sectors but no tracks, or the disc has no tracks. It can still be
    /// written as its original files.
    NoTrackLayout = -23,
}

/// What a host callback returns.
///
/// cbindgen:rename-all=QualifiedScreamingSnakeCase
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
pub enum SsCallbackStatus {
    Ok = 0,
    Error = -1,
    Cancelled = -2,
}

/// Errors from the C layer's own code, kept aside while the library runs
/// so the status can be recovered.
#[derive(Debug, Error)]
pub(crate) enum FfiError {
    #[error("a host callback cancelled the operation")]
    Cancelled,

    #[error("a host callback returned error code {0}")]
    Callback(i32),

    #[error(
        "the {length} bytes stored at offset {offset} run past the end \
        of the archive"
    )]
    PastEnd { offset: u64, length: usize },

    #[error("the archive's index has no chunk with hash {0}")]
    MissingChunk(String),
}

impl FfiError {
    /// Reads a host callback's return value. Any value other than
    /// `SS_CALLBACK_STATUS_OK` or `SS_CALLBACK_STATUS_CANCELLED` is an error.
    pub(crate) fn check(code: i32) -> Result<(), Self> {
        match code {
            code if code == SsCallbackStatus::Ok as i32 => Ok(()),
            code if code == SsCallbackStatus::Cancelled as i32 => {
                Err(Self::Cancelled)
            }
            code => Err(Self::Callback(code)),
        }
    }
}

impl IsCancelled for FfiError {
    fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

impl From<FfiError> for SsStatus {
    fn from(err: FfiError) -> Self {
        match err {
            FfiError::Cancelled => SsStatus::Cancelled,
            FfiError::Callback(_) => SsStatus::CallbackError,
            FfiError::PastEnd { .. } | FfiError::MissingChunk(_) => {
                SsStatus::DamagedData
            }
        }
    }
}

// These matches list every variant instead of ending in `_`, so adding an
// error doesn't compile until it has been given a status.
impl From<SpriteShrinkError> for SsStatus {
    fn from(err: SpriteShrinkError) -> Self {
        match err {
            SpriteShrinkError::Archive(e) => e.into(),
            SpriteShrinkError::Parsing(e) => e.into(),
            SpriteShrinkError::Processing(e) => e.into(),
            SpriteShrinkError::Serialization(e) => e.into(),
            // The library reads and writes nothing itself; this is zstd
            // failing to compress, or a resource it couldn't get.
            SpriteShrinkError::Io(_) => SsStatus::InternalError,
            SpriteShrinkError::External(_) => SsStatus::CallbackError,
            SpriteShrinkError::Cancelled => SsStatus::Cancelled,
        }
    }
}

impl From<ArchiveError> for SsStatus {
    fn from(err: ArchiveError) -> Self {
        match err {
            ArchiveError::CompressionError(_) | ArchiveError::ZstdError(_) => {
                SsStatus::CompressionFailed
            }
            ArchiveError::Dictionary(_) => SsStatus::DictionaryFailed,
            ArchiveError::Io(_)
            | ArchiveError::ThreadPool(_)
            | ArchiveError::ThreadPoolError(_)
            | ArchiveError::ManifestEncodeError(_)
            | ArchiveError::IndexEncodeError(_)
            | ArchiveError::WorkerError(_) => SsStatus::InternalError,
            ArchiveError::ProcessingError(e) => e.into(),
            ArchiveError::External(_) => SsStatus::CallbackError,
            ArchiveError::Decompression(_)
            | ArchiveError::ChunkHashMismatch { .. }
            | ArchiveError::ChunkTooShort { .. }
            | ArchiveError::ChunkTooLong { .. } => SsStatus::DamagedData,
            ArchiveError::Cancelled => SsStatus::Cancelled,
        }
    }
}

impl From<ParsingError> for SsStatus {
    fn from(err: ParsingError) -> Self {
        match err {
            ParsingError::ChunkTooLong { .. }
            | ParsingError::InvalidManifest(_)
            | ParsingError::ManifestDecodeError(_)
            | ParsingError::IndexDecodeError(_)
            | ParsingError::InvalidHeader(_)
            | ParsingError::InvalidFormatData(_)
            | ParsingError::SectionOutOfBounds(_)
            | ParsingError::TOCDecodeError(_) => SsStatus::InvalidArchive,
            ParsingError::InvalidEntryName { .. } => SsStatus::InvalidName,
            ParsingError::InvalidFileVersion(_) => SsStatus::UnsupportedVersion,
            ParsingError::UnsupportedHashType(_) => {
                SsStatus::UnsupportedHashType
            }
            // The C layer picks the type from the header, so a C host
            // can't cause this.
            ParsingError::HashTypeMismatch { .. } => SsStatus::InternalError,
        }
    }
}

impl From<ProcessingError> for SsStatus {
    fn from(err: ProcessingError) -> Self {
        match err {
            ProcessingError::SampleGeneration(_)
            | ProcessingError::DictionaryError(_) => SsStatus::DictionaryFailed,
            ProcessingError::HashMismatchError(_)
            | ProcessingError::InputChanged(_)
            | ProcessingError::VerificationError(_) => {
                SsStatus::VerificationFailed
            }
            ProcessingError::DuplicateInputName(_) => SsStatus::InvalidName,
            ProcessingError::InternalError(_)
            | ProcessingError::ThreadPanic(_) => SsStatus::InternalError,
            ProcessingError::SeekOutOfBounds(_) => SsStatus::ReadOutOfRange,
            ProcessingError::InvalidWindowSize(_) => {
                SsStatus::InvalidWindowSize
            }
            ProcessingError::InvalidDictionarySize(_) => {
                SsStatus::InvalidArgument
            }
            ProcessingError::External(_) => SsStatus::CallbackError,
            ProcessingError::Cancelled => SsStatus::Cancelled,
        }
    }
}

impl From<SerializationError> for SsStatus {
    fn from(err: SerializationError) -> Self {
        match err {
            SerializationError::ArchiveTooLarge(_) => SsStatus::ArchiveTooLarge,
            SerializationError::MissingChunk(_) => SsStatus::InvalidArgument,
            SerializationError::External(_) => SsStatus::CallbackError,
            SerializationError::Cancelled => SsStatus::Cancelled,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;
    use crate::lib_structs::HashType;

    /// The C status code `error` maps to.
    fn code(error: SpriteShrinkError) -> i32 {
        SsStatus::from(error) as i32
    }

    /// C hosts compare against these numbers, so each is written out
    /// rather than read from the enum.
    #[test]
    fn each_status_has_its_documented_number() {
        let statuses = [
            (SsStatus::Ok, 0),
            (SsStatus::NullArgument, -1),
            (SsStatus::InvalidArgument, -2),
            (SsStatus::InvalidArchive, -3),
            (SsStatus::UnsupportedVersion, -4),
            (SsStatus::UnsupportedHashType, -5),
            (SsStatus::ArchiveTooLarge, -6),
            (SsStatus::InvalidName, -7),
            (SsStatus::DamagedData, -8),
            (SsStatus::CallbackError, -9),
            (SsStatus::Cancelled, -10),
            (SsStatus::InternalError, -11),
            (SsStatus::DiscOutOfRange, -12),
            (SsStatus::FileOutOfRange, -13),
            (SsStatus::ReadOutOfRange, -14),
            (SsStatus::NoFileLayout, -15),
            (SsStatus::SplitRequired, -16),
            (SsStatus::InvalidWindowSize, -17),
            (SsStatus::DictionaryFailed, -18),
            (SsStatus::CompressionFailed, -19),
            (SsStatus::VerificationFailed, -20),
            (SsStatus::OutOfOrder, -21),
            (SsStatus::InvalidCueSheet, -22),
            (SsStatus::NoTrackLayout, -23),
        ];
        for (status, expected) in statuses {
            assert_eq!(status as i32, expected, "{status:?}");
        }

        let callbacks = [
            (SsCallbackStatus::Ok, 0),
            (SsCallbackStatus::Error, -1),
            (SsCallbackStatus::Cancelled, -2),
        ];
        for (status, expected) in callbacks {
            assert_eq!(status as i32, expected, "{status:?}");
        }
    }

    fn assert_statuses(cases: Vec<(SpriteShrinkError, SsStatus)>) {
        for (error, expected) in cases {
            let message = error.to_string();
            assert_eq!(SsStatus::from(error), expected, "{message}");
        }
    }

    #[test]
    fn each_parsing_error_maps_to_its_status() {
        assert_statuses(vec![
            (
                ParsingError::InvalidHeader(String::new()).into(),
                SsStatus::InvalidArchive,
            ),
            (
                ParsingError::ManifestDecodeError(String::new()).into(),
                SsStatus::InvalidArchive,
            ),
            (
                ParsingError::ChunkTooLong { file: 1, length: 0 }.into(),
                SsStatus::InvalidArchive,
            ),
            (
                ParsingError::InvalidManifest(String::new()).into(),
                SsStatus::InvalidArchive,
            ),
            (
                ParsingError::SectionOutOfBounds(String::new()).into(),
                SsStatus::InvalidArchive,
            ),
            (
                ParsingError::IndexDecodeError(String::new()).into(),
                SsStatus::InvalidArchive,
            ),
            (
                ParsingError::TOCDecodeError(String::new()).into(),
                SsStatus::InvalidArchive,
            ),
            (
                ParsingError::InvalidFormatData(String::new()).into(),
                SsStatus::InvalidArchive,
            ),
            (
                ParsingError::InvalidFileVersion(0).into(),
                SsStatus::UnsupportedVersion,
            ),
            (
                ParsingError::UnsupportedHashType(0).into(),
                SsStatus::UnsupportedHashType,
            ),
            (
                ParsingError::HashTypeMismatch {
                    archive: HashType::Xxh3_64,
                    asked: HashType::Xxh3_128,
                }
                .into(),
                SsStatus::InternalError,
            ),
            (
                ParsingError::InvalidEntryName {
                    name: String::new(),
                    reason: "",
                }
                .into(),
                SsStatus::InvalidName,
            ),
        ]);
    }

    #[test]
    fn each_archive_error_maps_to_its_status() {
        assert_statuses(vec![
            (
                ArchiveError::Dictionary(String::new()).into(),
                SsStatus::DictionaryFailed,
            ),
            (
                ArchiveError::CompressionError(String::new()).into(),
                SsStatus::CompressionFailed,
            ),
            (
                ArchiveError::ZstdError(String::new()).into(),
                SsStatus::CompressionFailed,
            ),
            (
                ArchiveError::Decompression(io::Error::other("bad frame"))
                    .into(),
                SsStatus::DamagedData,
            ),
            (
                ArchiveError::ChunkHashMismatch {
                    expected: String::new(),
                    actual: String::new(),
                }
                .into(),
                SsStatus::DamagedData,
            ),
            (
                ArchiveError::ChunkTooShort { expected: 2, actual: 1 }.into(),
                SsStatus::DamagedData,
            ),
            (
                ArchiveError::ChunkTooLong { limit: 1 }.into(),
                SsStatus::DamagedData,
            ),
            (
                ArchiveError::Io(io::Error::other("no threads")).into(),
                SsStatus::InternalError,
            ),
            (
                ArchiveError::ThreadPool(String::new()).into(),
                SsStatus::InternalError,
            ),
            (
                ArchiveError::ManifestEncodeError(String::new()).into(),
                SsStatus::InternalError,
            ),
            (
                ArchiveError::WorkerError(String::new()).into(),
                SsStatus::InternalError,
            ),
            (
                ArchiveError::External(String::new()).into(),
                SsStatus::CallbackError,
            ),
            (
                ArchiveError::ProcessingError(
                    ProcessingError::HashMismatchError(String::new()),
                )
                .into(),
                SsStatus::VerificationFailed,
            ),
        ]);
    }

    #[test]
    fn each_other_error_maps_to_its_status() {
        assert_statuses(vec![
            (
                ProcessingError::SampleGeneration(String::new()).into(),
                SsStatus::DictionaryFailed,
            ),
            (
                ProcessingError::HashMismatchError(String::new()).into(),
                SsStatus::VerificationFailed,
            ),
            (
                ProcessingError::VerificationError(String::new()).into(),
                SsStatus::VerificationFailed,
            ),
            (
                ProcessingError::InternalError(String::new()).into(),
                SsStatus::InternalError,
            ),
            (
                ProcessingError::ThreadPanic(String::new()).into(),
                SsStatus::InternalError,
            ),
            (
                ProcessingError::SeekOutOfBounds(String::new()).into(),
                SsStatus::ReadOutOfRange,
            ),
            (
                ProcessingError::InvalidWindowSize(0).into(),
                SsStatus::InvalidWindowSize,
            ),
            (
                ProcessingError::InvalidDictionarySize(0).into(),
                SsStatus::InvalidArgument,
            ),
            (
                ProcessingError::External(String::new()).into(),
                SsStatus::CallbackError,
            ),
            (
                SerializationError::MissingChunk(String::new()).into(),
                SsStatus::InvalidArgument,
            ),
            (
                SerializationError::ArchiveTooLarge(String::new()).into(),
                SsStatus::ArchiveTooLarge,
            ),
            (
                SerializationError::External(String::new()).into(),
                SsStatus::CallbackError,
            ),
            (io::Error::other("no threads").into(), SsStatus::InternalError),
            (
                SpriteShrinkError::External("host failed".into()),
                SsStatus::CallbackError,
            ),
        ]);
    }

    #[test]
    fn a_cancellation_from_any_module_reaches_c_as_cancelled() {
        let cancelled = [
            SpriteShrinkError::Cancelled,
            SpriteShrinkError::from(ArchiveError::Cancelled),
            SpriteShrinkError::from(ProcessingError::Cancelled),
            SpriteShrinkError::from(SerializationError::Cancelled),
            SpriteShrinkError::from(ArchiveError::ProcessingError(
                ProcessingError::Cancelled,
            )),
        ];

        for error in cancelled {
            assert_eq!(code(error), SsStatus::Cancelled as i32);
        }
    }

    #[test]
    fn a_callback_value_other_than_ok_or_cancelled_is_an_error() {
        FfiError::check(0).unwrap();
        assert!(matches!(FfiError::check(-2), Err(FfiError::Cancelled)));
        for code in [-1, 1, 42, i32::MIN] {
            assert!(
                matches!(FfiError::check(code), Err(FfiError::Callback(c)) if c == code)
            );
        }
    }
}
