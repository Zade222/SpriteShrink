//! The status codes the C functions return, and the errors behind them.

use std::{error::Error as StdError, io};

use sprite_shrink::{SpriteShrinkError, ffi::FFIStatus};
use thiserror::Error;

use crate::{
    lib_error_handling::SpriteShrinkCDError,
    reconstruction::ReconstructionError,
    util::UtilError,
};

/// What a `sprite_shrink_cd` C function did. Every function but the free
/// functions returns one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
#[must_use]
pub enum SsmdStatus {
    /// It succeeded.
    Ok = 0,
    /// A pointer or callback that must not be null was null.
    NullArgument = -1,
    /// The bytes aren't an SSMD archive, or its metadata is damaged.
    InvalidArchive = -2,
    /// The archive's format version is one this library can't read.
    UnsupportedVersion = -3,
    /// The archive's chunks use a hash this library doesn't know.
    UnsupportedHashType = -4,
    /// The archive's metadata is larger than the archive, or than this
    /// platform can hold in memory.
    ArchiveTooLarge = -5,
    /// There is no disc with that index.
    DiscOutOfRange = -6,
    /// The disc has no file with that index.
    FileOutOfRange = -7,
    /// The disc was archived before archives stored discs' files, so it
    /// can only be written as one file.
    NoFileLayout = -8,
    /// The disc is a GD-ROM or has sessions, so it can only be written as
    /// its original files.
    SplitRequired = -9,
    /// A name can't be used as a file name, or two of a disc's file names
    /// differ only in case.
    InvalidName = -10,
    /// The stored data doesn't rebuild the disc: a chunk or block failed
    /// to decode or to match its hash, or the disc failed its final check.
    DamagedData = -11,
    /// A host callback returned an error.
    CallbackError = -12,
    /// A host callback returned `SSMD_CALLBACK_STATUS_CANCELLED`.
    Cancelled = -13,
    /// A fault in this library.
    InternalError = -14,
    /// The disc has no sector with that index.
    SectorOutOfRange = -15,
}

/// What a host callback returns. Any value other than these two is an
/// error, as if `SSMD_CALLBACK_STATUS_ERROR` had been returned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
pub enum SsmdCallbackStatus {
    Ok = 0,
    Error = -1,
    Cancelled = -2,
}

/// Errors from the C layer's own code, carried through the library's
/// errors so the status can be recovered.
#[derive(Debug, Error)]
pub(crate) enum FfiError {
    #[error("a host callback cancelled the operation")]
    Cancelled,

    #[error("a host callback returned error code {0}")]
    Callback(i32),

    #[error("the {length} bytes stored at offset {offset} run past the end \
        of the archive")]
    PastEnd { offset: u64, length: usize },

    #[error("the disc's data runs past the end of its last file")]
    PastLastFile,

    #[error("the disc's data ended in file {file}, before its last file")]
    ShortOfLastFile { file: usize },
}

impl FfiError {
    /// Reads a host callback's return value.
    pub(crate) fn check(code: i32) -> Result<(), Self> {
        match code {
            code if code == SsmdCallbackStatus::Ok as i32 => Ok(()),
            code if code == SsmdCallbackStatus::Cancelled as i32 => {
                Err(Self::Cancelled)
            }
            code => Err(Self::Callback(code)),
        }
    }

    fn status(&self) -> SsmdStatus {
        match self {
            Self::Cancelled => SsmdStatus::Cancelled,
            Self::Callback(_) => SsmdStatus::CallbackError,
            Self::PastEnd { .. }
            | Self::PastLastFile
            | Self::ShortOfLastFile { .. } => SsmdStatus::DamagedData,
        }
    }
}

impl From<FfiError> for SsmdStatus {
    fn from(err: FfiError) -> Self {
        err.status()
    }
}

// These matches list every variant instead of ending in `_`, so adding an
// error doesn't compile until it has been given a status.
impl From<SpriteShrinkCDError> for SsmdStatus {
    fn from(err: SpriteShrinkCDError) -> Self {
        match err {
            SpriteShrinkCDError::Decode(_) => SsmdStatus::InvalidArchive,
            SpriteShrinkCDError::SpriteShrink(e) => e.into(),
            SpriteShrinkCDError::External(e) => external_status(e),
            SpriteShrinkCDError::Io(e) => io_status(&e),
            SpriteShrinkCDError::Reconstruction(e) => e.into(),
            SpriteShrinkCDError::Flac(_) => SsmdStatus::DamagedData,
            SpriteShrinkCDError::Util(e) => match e {
                UtilError::MissingHash(_)
                | UtilError::WrongReadLength { .. } => SsmdStatus::DamagedData,
                UtilError::WorkerStopped => SsmdStatus::InternalError,
            },
            SpriteShrinkCDError::Ecc(e) => match e {},
            /*Only compression returns these, and the C layer doesn't
            compress yet.*/
            SpriteShrinkCDError::Analysis(_)
            | SpriteShrinkCDError::Mapper(_)
            | SpriteShrinkCDError::Parse(_) => SsmdStatus::InternalError,
        }
    }
}

/// The status of an error the library carries as `External`: the C
/// layer's own, or `sprite_shrink`'s from decompressing a chunk.
fn external_status(err: Box<dyn StdError + Send + Sync>) -> SsmdStatus {
    match err.downcast::<FfiError>() {
        Ok(ffi) => ffi.status(),
        Err(err) => match err.downcast::<SpriteShrinkError>() {
            Ok(library) => (*library).into(),
            Err(_) => SsmdStatus::InternalError,
        },
    }
}

/// The status of a failed write. The only writer is the C layer's, which
/// wraps an `FfiError` in every error it returns.
fn io_status(err: &io::Error) -> SsmdStatus {
    err.get_ref()
        .and_then(|inner| inner.downcast_ref::<FfiError>())
        .map_or(SsmdStatus::InternalError, FfiError::status)
}

impl From<ReconstructionError> for SsmdStatus {
    fn from(err: ReconstructionError) -> Self {
        match err {
            ReconstructionError::InternalError(_)
            | ReconstructionError::ThreadPanic(_)
            | ReconstructionError::ReconstructionFailure => {
                SsmdStatus::InternalError
            }
            ReconstructionError::SectorOutOfRange { .. } => {
                SsmdStatus::SectorOutOfRange
            }
            ReconstructionError::EccError { .. }
            | ReconstructionError::HashMismatchError { .. }
            | ReconstructionError::UnsupportedType(_)
            | ReconstructionError::DataLengthMismatch { .. }
            | ReconstructionError::MissingSubheader(_)
            | ReconstructionError::MissingSectorData(_)
            | ReconstructionError::MissingExceptionData
            | ReconstructionError::ExceptionSectorOutOfRange { .. }
            | ReconstructionError::UnknownException(_)
            | ReconstructionError::ExceptionDataOutOfRange { .. }
            | ReconstructionError::UnknownSubheader(_)
            | ReconstructionError::UnorderedIndex(_)
            | ReconstructionError::Manifest(_)
            | ReconstructionError::AudioBlockHashMismatch { .. } => {
                SsmdStatus::DamagedData
            }
        }
    }
}

/// `sprite_shrink`'s errors, through the status its own C layer gives
/// them.
impl From<SpriteShrinkError> for SsmdStatus {
    fn from(err: SpriteShrinkError) -> Self {
        match FFIStatus::from(err) {
            FFIStatus::InvalidHeader
            | FFIStatus::InvalidMagicNumber
            | FFIStatus::ManifestDecodeError
            | FFIStatus::IndexDecodeError
            | FFIStatus::TocDecodeError
            | FFIStatus::InvalidFormatData
            | FFIStatus::SectionOutOfBounds
            | FFIStatus::DuplicateFilename => SsmdStatus::InvalidArchive,
            FFIStatus::UnsupportedVersion => SsmdStatus::UnsupportedVersion,
            FFIStatus::UnsupportedHashType => SsmdStatus::UnsupportedHashType,
            FFIStatus::InvalidEntryName => SsmdStatus::InvalidName,
            FFIStatus::DictionaryError
            | FFIStatus::CompressionError
            | FFIStatus::VerificationHashMismatch
            | FFIStatus::VerificationMissingChunk
            | FFIStatus::BufferTooSmall
            | FFIStatus::HashNotFound
            /*zstd reports a damaged chunk or dictionary as an I/O error.
            A host's callback errors reach this crate as `FfiError`s,
            never as `sprite_shrink` I/O errors.*/
            | FFIStatus::IoError => SsmdStatus::DamagedData,
            FFIStatus::CallbackError => SsmdStatus::CallbackError,
            FFIStatus::StatusCancelled => SsmdStatus::Cancelled,
            FFIStatus::StatusOk
            | FFIStatus::NullArgument
            | FFIStatus::InternalError
            | FFIStatus::ThreadPoolError
            | FFIStatus::InvalidString
            | FFIStatus::SerializationMissingChunk
            | FFIStatus::SeekOutOfBounds
            | FFIStatus::IncorrectArrayLength
            | FFIStatus::NoDataToProcess
            | FFIStatus::InvalidWindowSize
            | FFIStatus::ArchiveEncodeError
            | FFIStatus::ArchiveTooLarge => SsmdStatus::InternalError,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::DecodeError;
    use sprite_shrink::check_entry_name;

    /// C hosts compare against these numbers, so each one is written out
    /// rather than read from the enum.
    #[test]
    fn every_status_has_its_documented_number() {
        let statuses = [
            (SsmdStatus::Ok as i32, 0),
            (SsmdStatus::NullArgument as i32, -1),
            (SsmdStatus::InvalidArchive as i32, -2),
            (SsmdStatus::UnsupportedVersion as i32, -3),
            (SsmdStatus::UnsupportedHashType as i32, -4),
            (SsmdStatus::ArchiveTooLarge as i32, -5),
            (SsmdStatus::DiscOutOfRange as i32, -6),
            (SsmdStatus::FileOutOfRange as i32, -7),
            (SsmdStatus::NoFileLayout as i32, -8),
            (SsmdStatus::SplitRequired as i32, -9),
            (SsmdStatus::InvalidName as i32, -10),
            (SsmdStatus::DamagedData as i32, -11),
            (SsmdStatus::CallbackError as i32, -12),
            (SsmdStatus::Cancelled as i32, -13),
            (SsmdStatus::InternalError as i32, -14),
            (SsmdStatus::SectorOutOfRange as i32, -15),
            (SsmdCallbackStatus::Ok as i32, 0),
            (SsmdCallbackStatus::Error as i32, -1),
            (SsmdCallbackStatus::Cancelled as i32, -2),
        ];

        for (index, (actual, expected)) in statuses.into_iter().enumerate() {
            assert_eq!(actual, expected, "row {index}");
        }
    }

    #[test]
    fn errors_reach_c_as_their_status_however_they_are_wrapped() {
        let boxed = |e: SpriteShrinkError| SpriteShrinkCDError::External(Box::new(e));
        let host = |e: FfiError| SpriteShrinkCDError::External(Box::new(e));
        let written = |e: FfiError| SpriteShrinkCDError::Io(io::Error::other(e));
        let cases: Vec<(SpriteShrinkCDError, SsmdStatus)> = vec![
            (
                DecodeError::InvalidFormatData(String::new()).into(),
                SsmdStatus::InvalidArchive,
            ),
            (
                check_entry_name("../disc.bin")
                    .map_err(SpriteShrinkError::from)
                    .unwrap_err()
                    .into(),
                SsmdStatus::InvalidName,
            ),
            (
                boxed(SpriteShrinkError::External("read failed".into())),
                SsmdStatus::CallbackError,
            ),
            (boxed(SpriteShrinkError::Cancelled), SsmdStatus::Cancelled),
            // zstd's error for a damaged chunk, boxed as `write_disc` does
            // and wrapped as a sector read does.
            (
                boxed(SpriteShrinkError::Io(io::Error::other("bad frame"))),
                SsmdStatus::DamagedData,
            ),
            (
                SpriteShrinkError::Io(io::Error::other("bad frame")).into(),
                SsmdStatus::DamagedData,
            ),
            (ReconstructionError::UnorderedIndex("LBA map").into(), SsmdStatus::DamagedData),
            (
                ReconstructionError::DataLengthMismatch {
                    sector_type: String::new(),
                    expected: 2,
                    actual: 1,
                }.into(),
                SsmdStatus::DamagedData,
            ),
            (
                ReconstructionError::Manifest(
                    crate::ManifestError::TooManyFiles { files: 100 }
                ).into(),
                SsmdStatus::DamagedData,
            ),
            (host(FfiError::Cancelled), SsmdStatus::Cancelled),
            (host(FfiError::Callback(7)), SsmdStatus::CallbackError),
            (
                host(FfiError::PastEnd { offset: 0, length: 1 }),
                SsmdStatus::DamagedData,
            ),
            (written(FfiError::Cancelled), SsmdStatus::Cancelled),
            (written(FfiError::Callback(-1)), SsmdStatus::CallbackError),
            (written(FfiError::PastLastFile), SsmdStatus::DamagedData),
            (
                ReconstructionError::HashMismatchError {
                    orig_hash: String::new(),
                    calc_hash: String::new(),
                }.into(),
                SsmdStatus::DamagedData,
            ),
            (
                ReconstructionError::ThreadPanic(String::new()).into(),
                SsmdStatus::InternalError,
            ),
        ];

        for (error, expected) in cases {
            let message = error.to_string();
            assert_eq!(SsmdStatus::from(error), expected, "{message}");
        }
    }

    #[test]
    fn a_callback_value_other_than_ok_or_cancelled_is_an_error() {
        FfiError::check(0).unwrap();
        assert!(matches!(FfiError::check(-2), Err(FfiError::Cancelled)));
        for code in [-1, 1, 42, i32::MIN] {
            assert!(matches!(FfiError::check(code), Err(FfiError::Callback(c)) if c == code));
        }
    }
}
