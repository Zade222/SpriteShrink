//! The SSMC archive handle: opening an archive, reading what files it
//! holds, and freeing it.

use std::{
    ffi::{CString, c_char, c_void},
    fmt, mem, slice,
};

use crate::{
    ffi::ffi_status::{FfiError, SsStatus},
    lib_structs::{
        HASH_TYPE_XXH3_64, HASH_TYPE_XXH3_128, SSMC_UID,
        FileHeader, ParsedSSMC, SSMCFormatData,
    },
    parsing::{
        CheckedManifest,
        parse_file_header, parse_format_data, parse_ssmc_prefix
    },
};

/// Reads `length` bytes of the archive, starting `offset` bytes from its
/// start, into `buffer`.
///
/// It must fill all `length` bytes and return `SS_CALLBACK_STATUS_OK`, or
/// return another value to fail the operation:
/// `SS_CALLBACK_STATUS_CANCELLED` to cancel it, anything else for an error.
///
/// A host may use one archive from several threads at once, so it must be
/// thread-safe.
//
// `Option` so a null pointer from C is a `None` to check, not undefined
// behaviour; cbindgen writes it as a plain function pointer. It spells the
// signature out, as cbindgen doesn't follow an alias inside `Option`.
pub type SsmcReadFn = Option<unsafe extern "C" fn(
    user_data: *mut c_void,
    offset: u64,
    buffer: *mut u8,
    length: usize,
) -> i32>;

/// [`SsmcReadFn`] once checked not to be null.
type ReadCallback = unsafe extern "C" fn(
    user_data: *mut c_void,
    offset: u64,
    buffer: *mut u8,
    length: usize,
) -> i32;

/// Where the archive's bytes come from.
pub(crate) enum Source {
    /// The host's bytes, borrowed until the handle is freed.
    Memory { data: *const u8, len: usize },
    /// The host's read callback, and the archive's length as the host
    /// gave it.
    Reader { read: ReadCallback, user_data: *mut c_void, size: u64 },
}

// SAFETY: `Source` only reads through its pointers. The memory source's
// bytes are not written while the handle lives (the open functions'
// contract), so reading them from several threads is sound. The reader
// source's callback and `user_data` are documented as thread-safe for
// exactly this use.
unsafe impl Sync for Source {}

// SAFETY: as for `Sync`: the pointers are only read through, the memory
// stays valid and unchanged until the handle is freed on whichever thread,
// and the host's callback may be called from any thread.
unsafe impl Send for Source {}

impl Source {
    /// The archive's bytes from `offset` to `offset + length`, as their own
    /// copy.
    pub(crate) fn read(&self, offset: u64, length: usize) -> Result<Vec<u8>, FfiError> {
        let mut buffer = Vec::new();
        let bytes = self.read_into(offset, length, &mut buffer)?;
        // A memory source's bytes are borrowed; a callback's are in `buffer`.
        if matches!(self, Self::Memory { .. }) {
            return Ok(bytes.to_vec());
        }
        Ok(buffer)
    }

    /// The archive's bytes from `offset` to `offset + length`: borrowed
    /// from a memory source, or read into `scratch` through the callback.
    /// `scratch` keeps its allocation between reads, and what it held is
    /// overwritten, not zeroed again.
    pub(crate) fn read_into<'s>(
        &'s self,
        offset: u64,
        length: usize,
        scratch: &'s mut Vec<u8>,
    ) -> Result<&'s [u8], FfiError> {
        match *self {
            Self::Memory { data, len } => {
                // SAFETY: `ssmc_archive_open_memory`'s contract: `data` is
                // non-null (checked there) and points to `len` readable
                // bytes that stay valid and unchanged until the handle
                // holding this source is freed. That can't happen while
                // `self` is borrowed, which the returned slice keeps it, nor
                // while one of its file readers lives
                // (`ssmc_file_reader_open`'s contract).
                let bytes = unsafe { slice::from_raw_parts(data, len) };
                usize::try_from(offset).ok()
                    .and_then(|start| bytes.get(start..start.checked_add(length)?))
                    .ok_or(FfiError::PastEnd { offset, length })
            }
            Self::Reader { read, user_data, size } => {
                /*Data past the archive's end is damaged data, as it is for
                the memory source, and is refused before anything is
                allocated for it. A Vec can't hold more than isize::MAX
                bytes, which only a damaged length asks for, as no chunk
                is stored that long.*/
                let in_archive = u64::try_from(length).ok()
                    .and_then(|length| offset.checked_add(length))
                    .is_some_and(|end| end <= size);
                if !in_archive || isize::try_from(length).is_err() {
                    return Err(FfiError::PastEnd { offset, length });
                }
                // Zeroes only bytes it adds; the callback fills them all.
                scratch.resize(length, 0);
                // SAFETY: `scratch` is `length` writable, initialised bytes
                // for the whole call. `ssmc_archive_open_reader`'s contract
                // makes `read` safe to call with `user_data` from any
                // thread, filling at most `length` bytes.
                let code = unsafe {
                    read(user_data, offset, scratch.as_mut_ptr(), length)
                };
                FfiError::check(code)?;
                Ok(scratch)
            }
        }
    }
}

/// An archive's parsed metadata, in its hash width.
pub(crate) enum Parsed {
    U64(ParsedSSMC<u64>),
    U128(ParsedSSMC<u128>),
}

/// An open SSMC archive. Get one from `ssmc_archive_open_memory` or
/// `ssmc_archive_open_reader`, and free it with `ssmc_archive_free`.
///
/// Nothing in it changes after it's opened, so any of the functions that
/// take one may be called on it from several threads at once.
pub struct SsmcArchive {
    /// The metadata, without its table of contents: opening moves the
    /// names out of it into `names`.
    pub(crate) parsed: Parsed,
    pub(crate) source: Source,
    /// Each file's name, kept as C strings so they stay valid as long as
    /// the handle.
    names: Vec<CString>,
}

impl fmt::Debug for SsmcArchive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SsmcArchive")
            .field("files", &self.names.len())
            .finish_non_exhaustive()
    }
}

impl SsmcArchive {
    /// Parses the metadata in `prefix`, which may run past it.
    fn open(prefix: &[u8], source: Source) -> Result<Self, SsStatus> {
        let header = prefix.get(..FileHeader::HEADER_SIZE as usize)
            .ok_or(SsStatus::InvalidArchive)?;
        let header = parse_file_header(header)?;
        let mut parsed = match header.hash_type {
            HASH_TYPE_XXH3_64 => Parsed::U64(parse_ssmc_prefix(prefix)?),
            HASH_TYPE_XXH3_128 => Parsed::U128(parse_ssmc_prefix(prefix)?),
            _ => return Err(SsStatus::UnsupportedHashType),
        };
        /*The names are all the handle needs of the table of contents, so
        it's taken apart for them rather than kept beside them.*/
        let toc = match &mut parsed {
            Parsed::U64(parsed) => mem::take(&mut parsed.toc),
            Parsed::U128(parsed) => mem::take(&mut parsed.toc),
        };
        /*`parse_ssmc_prefix` has checked every name with
        `check_entry_name`, which refuses control characters, so a nul byte
        can't get here.*/
        let names = toc.into_iter()
            .map(|entry| CString::new(entry.filename))
            .collect::<Result<_, _>>()
            .map_err(|_nul_byte| SsStatus::InvalidName)?;
        Ok(Self { parsed, source, names })
    }

    /// The number of files.
    pub(crate) fn file_count(&self) -> usize {
        self.names.len()
    }

    /// The length in bytes of file `file`.
    pub(crate) fn file_size(&self, file: usize) -> Result<u64, SsStatus> {
        let size = match &self.parsed {
            Parsed::U64(parsed) => parsed.manifests.get(file).map(CheckedManifest::size),
            Parsed::U128(parsed) => parsed.manifests.get(file).map(CheckedManifest::size),
        };
        size.ok_or(SsStatus::FileOutOfRange)
    }
}

/// Writes `value` to `out`, or returns `NullArgument` if `out` is null.
///
/// # Safety
///
/// A non-null `out` must be valid for writing one `T`.
unsafe fn write_out<T>(out: *mut T, value: T) -> SsStatus {
    if out.is_null() {
        return SsStatus::NullArgument;
    }
    // SAFETY: `out` is non-null (checked above), and the caller guarantees
    // it's valid for writing one `T`.
    unsafe { out.write(value) };
    SsStatus::Ok
}

/// Borrows the archive behind `archive`, or returns `NullArgument`.
///
/// # Safety
///
/// A non-null `archive` must come from one of the open functions and not
/// have been freed; the reference must not outlive it.
pub(crate) unsafe fn archive_ref<'a>(
    archive: *const SsmcArchive,
) -> Result<&'a SsmcArchive, SsStatus> {
    // SAFETY: the caller guarantees a non-null `archive` points to a live
    // `SsmcArchive` boxed by `into_handle`, which nothing mutates.
    unsafe { archive.as_ref() }.ok_or(SsStatus::NullArgument)
}

/// Boxes `archive` and writes it to `out_archive`.
///
/// # Safety
///
/// `out_archive` must be non-null and valid for writing one pointer.
unsafe fn into_handle(
    archive: Result<SsmcArchive, SsStatus>,
    out_archive: *mut *mut SsmcArchive,
) -> SsStatus {
    match archive {
        Ok(archive) => {
            // SAFETY: the caller guarantees `out_archive` is non-null and
            // valid for writing one pointer.
            unsafe { out_archive.write(Box::into_raw(Box::new(archive))) };
            SsStatus::Ok
        }
        Err(status) => status,
    }
}

/// Opens an archive held in memory.
///
/// The library borrows `data` and reads the files' stored data from it
/// when they are written or read; it copies only the archive's metadata
/// (its tables, dictionary and file manifests). For a large archive `data`
/// should be the archive file mapped into memory, so the system loads only
/// the pages read and can drop them again; reading the whole file into
/// allocated memory instead holds all of it in RAM. Without memory mapping,
/// use `ssmc_archive_open_reader`.
///
/// A mapped file must not be shortened while it is mapped: on most
/// systems, reading a page past the new end kills the process.
///
/// # Returns
///
/// * `SS_STATUS_OK`, with the handle written to `out_archive`.
/// * `SS_STATUS_NULL_ARGUMENT` if `data` or `out_archive` is null.
/// * `SS_STATUS_INVALID_ARCHIVE`, `SS_STATUS_UNSUPPORTED_VERSION`,
///   `SS_STATUS_UNSUPPORTED_HASH_TYPE` or `SS_STATUS_INVALID_NAME` (a
///   file's name can't be a file name) if the archive can't be read.
///
/// # Safety
///
/// - `data` must point to `len` readable bytes that stay valid, and are
///   not written to, until the handle is freed.
/// - `out_archive` must be valid for writing one pointer.
/// - The handle must be freed with `ssmc_archive_free` exactly once.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmc_archive_open_memory(
    data: *const u8,
    len: usize,
    out_archive: *mut *mut SsmcArchive,
) -> SsStatus {
    if data.is_null() || out_archive.is_null() {
        return SsStatus::NullArgument;
    }
    // SAFETY: `data` is non-null (checked above), and the caller guarantees
    // it points to `len` readable bytes, unchanged while this borrow lives.
    let bytes = unsafe { slice::from_raw_parts(data, len) };
    let archive = SsmcArchive::open(bytes, Source::Memory { data, len });
    // SAFETY: `out_archive` is non-null (checked above), and the caller
    // guarantees it's valid for writing one pointer.
    unsafe { into_handle(archive, out_archive) }
}

/// Opens an archive whose bytes are read through `read`.
///
/// Opening reads the archive's header, format data and metadata (its
/// tables, dictionary and file manifests) and keeps the metadata; writing
/// or reading a file reads its stored data as it goes. Nothing else is held
/// in memory.
///
/// `archive_size` is the archive's length in bytes. Metadata that claims to
/// run past it is refused before anything is allocated for it.
///
/// # Returns
///
/// * `SS_STATUS_OK`, with the handle written to `out_archive`.
/// * `SS_STATUS_NULL_ARGUMENT` if `read` or `out_archive` is null.
/// * `SS_STATUS_ARCHIVE_TOO_LARGE` if the metadata runs past
///   `archive_size` or doesn't fit in this platform's memory.
/// * `SS_STATUS_CANCELLED` or `SS_STATUS_CALLBACK_ERROR` if `read` fails.
/// * `SS_STATUS_INVALID_ARCHIVE`, `SS_STATUS_UNSUPPORTED_VERSION`,
///   `SS_STATUS_UNSUPPORTED_HASH_TYPE` or `SS_STATUS_INVALID_NAME` (a
///   file's name can't be a file name) if the archive can't be read.
///
/// # Safety
///
/// - `read` must be safe to call with `user_data` from any thread, at the
///   same time from several, until the handle is freed, and must write at
///   most `length` bytes to `buffer`.
/// - `out_archive` must be valid for writing one pointer.
/// - The handle must be freed with `ssmc_archive_free` exactly once.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmc_archive_open_reader(
    read: SsmcReadFn,
    user_data: *mut c_void,
    archive_size: u64,
    out_archive: *mut *mut SsmcArchive,
) -> SsStatus {
    let Some(read) = read else {
        return SsStatus::NullArgument;
    };
    if out_archive.is_null() {
        return SsStatus::NullArgument;
    }
    let source = Source::Reader { read, user_data, size: archive_size };
    let archive = read_prefix(&source, archive_size)
        .and_then(|prefix| SsmcArchive::open(&prefix, source));
    // SAFETY: `out_archive` is non-null (checked above), and the caller
    // guarantees it's valid for writing one pointer.
    unsafe { into_handle(archive, out_archive) }
}

/// Reads the archive's metadata prefix through `source`: the header, then
/// the format data it points to, then everything up to the end of the last
/// metadata section.
fn read_prefix(source: &Source, archive_size: u64) -> Result<Vec<u8>, SsStatus> {
    let read = |offset: u64, length: u64| {
        let end = offset.checked_add(length).ok_or(SsStatus::ArchiveTooLarge)?;
        if end > archive_size {
            return Err(SsStatus::ArchiveTooLarge);
        }
        // A Vec holds at most isize::MAX bytes, less than usize::MAX.
        let length = isize::try_from(length)
            .map_err(|_too_long| SsStatus::ArchiveTooLarge)?
            .unsigned_abs();
        source.read(offset, length).map_err(SsStatus::from)
    };

    let header = parse_file_header(&read(0, FileHeader::HEADER_SIZE.into())?)?;
    if header.format_id != SSMC_UID {
        return Err(SsStatus::InvalidArchive);
    }
    let format_data: SSMCFormatData = parse_format_data(&read(
        header.format_data_offset.into(),
        SSMCFormatData::SIZE,
    )?)?;
    /*Read only as far as the metadata goes. `data_offset` is where the
    stored data starts, which nothing checks is near the metadata's end, so
    a damaged one could otherwise read the whole archive into memory. A
    region that doesn't end in a u64 is left for the parser to refuse.*/
    let regions = [
        (u64::from(header.enc_toc_offset), u64::from(header.enc_toc_length)),
        (u64::from(header.format_data_offset), SSMCFormatData::SIZE),
        (format_data.enc_manifest.offset, format_data.enc_manifest.length),
        (format_data.data_dictionary.offset, format_data.data_dictionary.length),
        (format_data.enc_chunk_index.offset, format_data.enc_chunk_index.length),
    ];
    let end = regions.into_iter()
        .map(|(offset, length)| offset.checked_add(length))
        .try_fold(0, |end, region_end| region_end.map(|region_end| end.max(region_end)))
        .ok_or(SsStatus::InvalidArchive)?;
    read(0, end)
}

/// Frees an archive. A null `archive` is ignored.
///
/// # Safety
///
/// A non-null `archive` must come from one of the open functions, not have
/// been freed already, and not be used afterwards, nor while this runs.
/// Every file reader of it must have been freed first.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ssmc_archive_free(archive: *mut SsmcArchive) {
    if !archive.is_null() {
        // SAFETY: `archive` is non-null (checked above), and the caller
        // guarantees it's a pointer `into_handle` made with
        // `Box::into_raw`, not freed yet and not used again.
        drop(unsafe { Box::from_raw(archive) });
    }
}

/// Writes the number of files in the archive to `out_count`. Files are
/// numbered from 0, in the order the archive lists them.
///
/// # Returns
///
/// `SS_STATUS_OK`, or `SS_STATUS_NULL_ARGUMENT` if a pointer is null.
///
/// # Safety
///
/// `archive` must be a live handle and `out_count` valid for writing one
/// `size_t`.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmc_archive_file_count(
    archive: *const SsmcArchive,
    out_count: *mut usize,
) -> SsStatus {
    // SAFETY: the caller guarantees `archive` is null or a live handle.
    let archive = match unsafe { archive_ref(archive) } {
        Ok(archive) => archive,
        Err(status) => return status,
    };
    // SAFETY: the caller guarantees `out_count` is null or valid for
    // writing one `usize`.
    unsafe { write_out(out_count, archive.file_count()) }
}

/// Runs `get` on `archive` and writes its result to `out`.
///
/// # Safety
///
/// A non-null `archive` must be a live handle, and a non-null `out` valid
/// for writing one `T`.
unsafe fn archive_value<T>(
    archive: *const SsmcArchive,
    out: *mut T,
    get: impl FnOnce(&SsmcArchive) -> Result<T, SsStatus>,
) -> SsStatus {
    if out.is_null() {
        return SsStatus::NullArgument;
    }
    // SAFETY: the caller guarantees `archive` is null or a live handle.
    let value = unsafe { archive_ref(archive) }.and_then(get);
    match value {
        // SAFETY: `out` is non-null (checked above), and the caller
        // guarantees it's valid for writing one `T`.
        Ok(value) => unsafe { write_out(out, value) },
        Err(status) => status,
    }
}

/// Writes file `file`'s name to `out_name`: the name it was archived
/// under, such as `Game (USA).sfc`, as UTF-8 ending in a nul byte. Opening
/// the archive checked it can be used as a file name in a folder. The
/// string belongs to the archive and stays valid until the archive is
/// freed.
///
/// # Returns
///
/// `SS_STATUS_OK`, `SS_STATUS_NULL_ARGUMENT` if a pointer is null, or
/// `SS_STATUS_FILE_OUT_OF_RANGE`.
///
/// # Safety
///
/// `archive` must be a live handle and `out_name` valid for writing one
/// pointer.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmc_file_name(
    archive: *const SsmcArchive,
    file: usize,
    out_name: *mut *const c_char,
) -> SsStatus {
    // SAFETY: the caller guarantees `archive` is null or a live handle and
    // `out_name` null or valid for writing one pointer.
    unsafe {
        archive_value(archive, out_name, |archive| {
            archive.names.get(file)
                .map(|name| name.as_ptr())
                .ok_or(SsStatus::FileOutOfRange)
        })
    }
}

/// Writes file `file`'s length in bytes to `out_size`.
///
/// # Returns
///
/// `SS_STATUS_OK`, `SS_STATUS_NULL_ARGUMENT` if a pointer is null, or
/// `SS_STATUS_FILE_OUT_OF_RANGE`.
///
/// # Safety
///
/// `archive` must be a live handle and `out_size` valid for writing one
/// `uint64_t`.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmc_file_size(
    archive: *const SsmcArchive,
    file: usize,
    out_size: *mut u64,
) -> SsStatus {
    // SAFETY: the caller guarantees `archive` is null or a live handle and
    // `out_size` null or valid for writing one `u64`.
    unsafe { archive_value(archive, out_size, |archive| archive.file_size(file)) }
}
