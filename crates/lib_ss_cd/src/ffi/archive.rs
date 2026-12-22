//! The archive handle: opening an archive, reading what it holds, and
//! freeing it.

use std::{
    collections::HashSet,
    ffi::{CString, c_char, c_void},
    fmt, slice,
};

use sprite_shrink::{
    HASH_TYPE_XXH3_64, HASH_TYPE_XXH3_128, FileHeader, Hashable,
    check_entry_name, ffi::SsStatus, parse_file_header,
};

use crate::{
    cue_gen::{generate_cue_string, generate_split_cue_string, track_files},
    decode::{parse_ssmd_format_data, parse_ssmd_prefix},
    ffi::status::FfiError,
    lib_structs::{
        SSMD_UID, DiscFile, DiscManifest, ParsedSSMD, SSMDFormatData,
    },
};

/// How a disc is cut into files, for the `layout` argument of
/// `ssmd_disc_file_count`, `ssmd_disc_file_name`, `ssmd_disc_file_size`,
/// `ssmd_disc_cue_sheet` and `ssmd_disc_write`, which take it as a
/// `uint32_t`.
///
/// * `SSMD_LAYOUT_JOINED`: one file, named as `ssmd_disc_name` gives. Not
///   for a GD-ROM or a disc with sessions (see `ssmd_disc_keeps_layout`).
/// * `SSMD_LAYOUT_ORIGINAL`: the files the disc was archived from, with
///   their names, in the layout of its CUE sheet.
/// * `SSMD_LAYOUT_TRACKS`: one file per track, as Redump stores discs,
///   named `<disc> (Track N).bin` after the disc's name without `.bin`
///   (two digits from 10 tracks; a one-track disc is `<disc>.bin`). Each
///   track's pregap, if it's in the data, is at the start of its file.
//
// The functions take a `u32`, not this enum: a C caller can pass any
// number, and an enum argument holding a value with no variant would be
// undefined behaviour in Rust.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum SsmdLayout {
    Joined = 0,
    Original = 1,
    Tracks = 2,
}

impl TryFrom<u32> for SsmdLayout {
    type Error = SsStatus;

    /// The layout numbered `value`, or `InvalidArgument` for a number that
    /// isn't one.
    fn try_from(value: u32) -> Result<Self, SsStatus> {
        match value {
            0 => Ok(Self::Joined),
            1 => Ok(Self::Original),
            2 => Ok(Self::Tracks),
            _ => Err(SsStatus::InvalidArgument),
        }
    }
}

/// Reads `length` bytes of the archive, starting `offset` bytes from its
/// start, into `buffer`. One call can cover several chunks stored close
/// together, and the bytes between them.
///
/// It must fill all `length` bytes and return `SS_CALLBACK_STATUS_OK`,
/// or return another value to fail the operation:
/// `SS_CALLBACK_STATUS_CANCELLED` to cancel it, anything else for an
/// error.
///
/// While a disc is written, the library calls it from several threads at
/// once, so it must be thread-safe.
//
// `Option` so a null pointer from C is a `None` to check, not undefined
// behaviour; cbindgen writes it as a plain function pointer. It spells the
// signature out, as cbindgen doesn't follow an alias inside `Option`.
pub type SsmdReadFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        offset: u64,
        buffer: *mut u8,
        length: usize,
    ) -> i32,
>;

/// [`SsmdReadFn`] once checked not to be null.
pub(crate) type ReadCallback = unsafe extern "C" fn(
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
// exactly this use, the decoder threads of `ssmd_disc_write`.
unsafe impl Sync for Source {}

// SAFETY: as for `Sync`: the pointers are only read through, the memory
// stays valid and unchanged until the handle is freed on whichever thread,
// and the host's callback may be called from any thread.
unsafe impl Send for Source {}

impl Source {
    /// The archive's bytes from `offset` to `offset + length`.
    pub(crate) fn read(
        &self,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, FfiError> {
        match *self {
            Self::Memory { data, len } => {
                // SAFETY: `ssmd_archive_open_memory`'s contract: `data` is
                // non-null (checked there) and points to `len` readable
                // bytes that stay valid and unchanged until the handle
                // holding this source is freed. That can't happen during a
                // call that borrows the handle, nor while one of its disc
                // readers lives (`ssmd_disc_reader_open`'s contract).
                let bytes = unsafe { slice::from_raw_parts(data, len) };
                usize::try_from(offset)
                    .ok()
                    .and_then(|start| {
                        bytes.get(start..start.checked_add(length)?)
                    })
                    .map(<[u8]>::to_vec)
                    .ok_or(FfiError::PastEnd { offset, length })
            }
            Self::Reader { read, user_data, size } => {
                /*Data past the archive's end is damaged data, as it is for
                the memory source, and is refused before anything is
                allocated for it. A Vec can't hold more than isize::MAX
                bytes, which only a damaged length asks for, as no chunk
                is stored that long.*/
                let in_archive = u64::try_from(length)
                    .ok()
                    .and_then(|length| offset.checked_add(length))
                    .is_some_and(|end| end <= size);
                if !in_archive || isize::try_from(length).is_err() {
                    return Err(FfiError::PastEnd { offset, length });
                }
                let mut buffer = vec![0_u8; length];
                // SAFETY: `buffer` is `length` writable, initialised bytes
                // for the whole call. `ssmd_archive_open_reader`'s contract
                // makes `read` safe to call with `user_data` from any
                // thread, filling at most `length` bytes.
                let code = unsafe {
                    read(user_data, offset, buffer.as_mut_ptr(), length)
                };
                FfiError::check(code)?;
                Ok(buffer)
            }
        }
    }
}

/// An archive's parsed metadata, in its hash width.
pub(crate) enum Parsed {
    U64(ParsedSSMD<u64>),
    U128(ParsedSSMD<u128>),
}

/// What the accessors hand out for one disc, worked out once on opening so
/// strings stay valid as long as the handle.
pub(crate) struct DiscInfo {
    pub(crate) name: CString,
    pub(crate) size: u64,
    pub(crate) collection: u8,
    pub(crate) keeps_layout: bool,
    /// The disc as one file, named `name`.
    joined: FileLayout,
    /// The disc as the files it was archived from.
    pub(crate) original: FileLayout,
    /// The disc as one file per track, or `NoTrackLayout` if it can't be
    /// cut that way.
    tracks: Result<FileLayout, SsStatus>,
}

impl DiscInfo {
    /// The files `layout`, an `SsmdLayout` from C, cuts the disc into.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a number that isn't an `SsmdLayout`,
    /// `SplitRequired` for `Joined` on a disc that keeps its layout, or
    /// `NoTrackLayout` for `Tracks` on a disc that can't be cut per track.
    pub(crate) fn layout(&self, layout: u32) -> Result<&FileLayout, SsStatus> {
        match SsmdLayout::try_from(layout)? {
            SsmdLayout::Joined if self.keeps_layout => {
                Err(SsStatus::SplitRequired)
            }
            SsmdLayout::Joined => Ok(&self.joined),
            SsmdLayout::Original => Ok(&self.original),
            SsmdLayout::Tracks => {
                self.tracks.as_ref().map_err(|&status| status)
            }
        }
    }
}

/// The files one layout cuts a disc into.
pub(crate) struct FileLayout {
    pub(crate) files: Vec<FileInfo>,
    /// Why the disc can't be written as these files, if it can't.
    pub(crate) unwritable: Option<SsStatus>,
}

impl FileLayout {
    /// `files`, and whether the disc of `size` bytes can be written as
    /// them.
    fn new(files: &[DiscFile], size: u64) -> Self {
        let files: Vec<FileInfo> = files
            .iter()
            .map(|file| FileInfo {
                name: check_entry_name(&file.name)
                    .ok()
                    .and_then(|()| CString::new(file.name.as_str()).ok()),
                size: u64::from(file.sector_count) * 2352,
            })
            .collect();
        let unwritable = unwritable(&files, size);
        Self { files, unwritable }
    }
}

pub(crate) struct FileInfo {
    /// `None` if the name fails `check_entry_name`.
    pub(crate) name: Option<CString>,
    pub(crate) size: u64,
}

/// An open SSMD archive. Get one from `ssmd_archive_open_memory` or
/// `ssmd_archive_open_reader`, and free it with `ssmd_archive_free`.
///
/// Nothing in it changes after it's opened, so any of the functions that
/// take one may be called on it from several threads at once.
pub struct SsmdArchive {
    pub(crate) parsed: Parsed,
    pub(crate) source: Source,
    pub(crate) discs: Vec<DiscInfo>,
}

impl fmt::Debug for SsmdArchive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SsmdArchive")
            .field("discs", &self.discs.len())
            .finish_non_exhaustive()
    }
}

impl SsmdArchive {
    /// Parses the metadata in `prefix`, which may run past it.
    fn open(prefix: &[u8], source: Source) -> Result<Self, SsStatus> {
        let header = prefix
            .get(..FileHeader::HEADER_SIZE as usize)
            .ok_or(SsStatus::InvalidArchive)?;
        let header = parse_file_header(header)?;
        let parsed = match header.hash_type {
            HASH_TYPE_XXH3_64 => Parsed::U64(parse_ssmd_prefix(prefix)?),
            HASH_TYPE_XXH3_128 => Parsed::U128(parse_ssmd_prefix(prefix)?),
            _ => return Err(SsStatus::UnsupportedHashType),
        };
        let discs = match &parsed {
            Parsed::U64(parsed) => disc_infos(parsed)?,
            Parsed::U128(parsed) => disc_infos(parsed)?,
        };
        Ok(Self { parsed, source, discs })
    }

    pub(crate) fn disc(&self, disc: usize) -> Result<&DiscInfo, SsStatus> {
        self.discs.get(disc).ok_or(SsStatus::DiscOutOfRange)
    }
}

fn disc_infos<H>(parsed: &ParsedSSMD<H>) -> Result<Vec<DiscInfo>, SsStatus> {
    parsed
        .toc
        .iter()
        .zip(&parsed.disc_manifests)
        .map(|(entry, manifest)| {
            /*`parse_ssmd_prefix` has checked every disc name with
            `check_entry_name`, which refuses control characters, so a nul
            byte can't get here.*/
            let name = CString::new(entry.filename.as_str())
                .map_err(|_nul_byte| SsStatus::InvalidName)?;
            let size = disc_size(manifest);
            let joined = FileLayout {
                files: vec![FileInfo { name: Some(name.clone()), size }],
                unwritable: None,
            };
            let original = FileLayout::new(&manifest.files, size);
            let tracks = track_files(manifest, &entry.filename)
                .map(|files| FileLayout::new(&files, size))
                .map_err(|_problem| SsStatus::NoTrackLayout);
            Ok(DiscInfo {
                name,
                size,
                collection: entry.collection_id,
                keeps_layout: manifest.keeps_layout(),
                joined,
                original,
                tracks,
            })
        })
        .collect()
}

/// The disc's length in bytes, as `write_disc` writes it.
fn disc_size<H>(manifest: &DiscManifest<H>) -> u64 {
    manifest
        .rle_sector_map
        .runs
        .iter()
        .fold(0_u64, |total, &(count, _)| total.saturating_add(count.into()))
        .saturating_mul(2352)
}

/// Why a disc of `size` bytes can't be written as `files`: a name that
/// can't be a file name, two names that differ only in case (one file
/// would replace the other on Windows and macOS), or files that don't add
/// up to the disc.
fn unwritable(files: &[FileInfo], size: u64) -> Option<SsStatus> {
    /*Damage first: a disc reader refuses only a disc whose files don't add
    up, so that must show even when a name is unusable too.*/
    let total =
        files.iter().fold(0_u64, |total, file| total.saturating_add(file.size));
    if total != size {
        return Some(SsStatus::DamagedData);
    }
    let mut seen = HashSet::new();
    let names_ok = files.iter().all(|file| {
        file.name.as_ref().is_some_and(|name| {
            seen.insert(name.to_string_lossy().to_lowercase())
        })
    });
    (!names_ok).then_some(SsStatus::InvalidName)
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
unsafe fn archive_ref<'a>(
    archive: *const SsmdArchive,
) -> Result<&'a SsmdArchive, SsStatus> {
    // SAFETY: the caller guarantees a non-null `archive` points to a live
    // `SsmdArchive` boxed by `into_handle`, which nothing mutates.
    unsafe { archive.as_ref() }.ok_or(SsStatus::NullArgument)
}

/// Boxes `archive` and writes it to `out_archive`.
///
/// # Safety
///
/// `out_archive` must be non-null and valid for writing one pointer.
unsafe fn into_handle(
    archive: Result<SsmdArchive, SsStatus>,
    out_archive: *mut *mut SsmdArchive,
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
/// The library borrows `data` and reads the discs' stored data from it
/// when they are written; it copies only the archive's metadata (its
/// tables, dictionary and disc layouts). For a large archive `data` should
/// be the archive file mapped into memory, so the system loads only the
/// pages read and can drop them again; reading the whole file into
/// allocated memory instead holds all of it in RAM. Without memory
/// mapping, use `ssmd_archive_open_reader`.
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
///   disc's name can't be a file name) if the archive can't be read.
///
/// # Safety
///
/// - `data` must point to `len` readable bytes that stay valid, and are
///   not written to, until the handle is freed.
/// - `out_archive` must be valid for writing one pointer.
/// - The handle must be freed with `ssmd_archive_free` exactly once.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_archive_open_memory(
    data: *const u8,
    len: usize,
    out_archive: *mut *mut SsmdArchive,
) -> SsStatus {
    if data.is_null() || out_archive.is_null() {
        return SsStatus::NullArgument;
    }
    // SAFETY: `data` is non-null (checked above), and the caller guarantees
    // it points to `len` readable bytes, unchanged while this borrow lives.
    let bytes = unsafe { slice::from_raw_parts(data, len) };
    let archive = SsmdArchive::open(bytes, Source::Memory { data, len });
    // SAFETY: `out_archive` is non-null (checked above), and the caller
    // guarantees it's valid for writing one pointer.
    unsafe { into_handle(archive, out_archive) }
}

/// Opens an archive whose bytes are read through `read`.
///
/// Opening reads the archive's header, format data and metadata (its
/// tables, dictionary and disc layouts) and keeps the metadata; writing a
/// disc reads its stored data as it goes. Nothing else is held in memory.
///
/// `archive_size` is the archive's length in bytes. Metadata that claims to
/// run past it is refused before anything is allocated for it.
///
/// # Returns
///
/// * `SS_STATUS_OK`, with the handle written to `out_archive`.
/// * `SS_STATUS_NULL_ARGUMENT` if `read` or `out_archive` is null.
/// * `SS_STATUS_ARCHIVE_TOO_LARGE` if the archive is cut short (its
///   metadata runs past `archive_size`) or the metadata doesn't fit in
///   this platform's memory.
/// * `SS_STATUS_CANCELLED` or `SS_STATUS_CALLBACK_ERROR` if `read`
///   fails.
/// * `SS_STATUS_INVALID_ARCHIVE`, `SS_STATUS_UNSUPPORTED_VERSION`,
///   `SS_STATUS_UNSUPPORTED_HASH_TYPE` or `SS_STATUS_INVALID_NAME` (a
///   disc's name can't be a file name) if the archive can't be read,
///   including a metadata section that runs past the start of the stored
///   data.
///
/// # Safety
///
/// - `read` must be safe to call with `user_data` from any thread, at the
///   same time from several, until the handle is freed, and must write at
///   most `length` bytes to `buffer`.
/// - `out_archive` must be valid for writing one pointer.
/// - The handle must be freed with `ssmd_archive_free` exactly once.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_archive_open_reader(
    read: SsmdReadFn,
    user_data: *mut c_void,
    archive_size: u64,
    out_archive: *mut *mut SsmdArchive,
) -> SsStatus {
    let Some(read) = read else {
        return SsStatus::NullArgument;
    };
    if out_archive.is_null() {
        return SsStatus::NullArgument;
    }
    let source = Source::Reader { read, user_data, size: archive_size };
    let archive = read_prefix(&source, archive_size)
        .and_then(|prefix| SsmdArchive::open(&prefix, source));
    // SAFETY: `out_archive` is non-null (checked above), and the caller
    // guarantees it's valid for writing one pointer.
    unsafe { into_handle(archive, out_archive) }
}

/// Reads the archive's metadata prefix through `source`: the header, then
/// the format data it points to, then everything up to the end of the last
/// metadata section.
fn read_prefix(
    source: &Source,
    archive_size: u64,
) -> Result<Vec<u8>, SsStatus> {
    let read = |offset: u64, length: u64| {
        let end =
            offset.checked_add(length).ok_or(SsStatus::ArchiveTooLarge)?;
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
    if header.format_id != SSMD_UID {
        return Err(SsStatus::InvalidArchive);
    }
    let format_data = parse_ssmd_format_data(&read(
        header.format_data_offset.into(),
        SSMDFormatData::SIZE,
    )?)?;
    /*Read only as far as the metadata goes, not to `audio_data.offset`.
    metadata_end refuses a section that ends past the audio or data, so one
    damaged length or offset is caught before this read. A length and offset
    damaged to match still get through, bounded by `archive_size`.*/
    let end = format_data.metadata_end(&header)?;
    read(0, end)
}

/// Frees an archive. A null `archive` is ignored.
///
/// # Safety
///
/// A non-null `archive` must come from one of the open functions, not have
/// been freed already, and not be used afterwards, nor while this runs.
/// Every disc reader of it must have been freed first.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ssmd_archive_free(archive: *mut SsmdArchive) {
    if !archive.is_null() {
        // SAFETY: `archive` is non-null (checked above), and the caller
        // guarantees it's a pointer `into_handle` made with
        // `Box::into_raw`, not freed yet and not used again.
        drop(unsafe { Box::from_raw(archive) });
    }
}

/// Writes the number of discs in the archive to `out_count`. Discs are
/// numbered from 0.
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
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_archive_disc_count(
    archive: *const SsmdArchive,
    out_count: *mut usize,
) -> SsStatus {
    // SAFETY: the caller guarantees `archive` is null or a live handle.
    let archive = match unsafe { archive_ref(archive) } {
        Ok(archive) => archive,
        Err(status) => return status,
    };
    // SAFETY: the caller guarantees `out_count` is null or valid for
    // writing one `usize`.
    unsafe { write_out(out_count, archive.discs.len()) }
}

/// Runs `get` on disc `disc` of `archive` and writes its result to `out`.
///
/// # Safety
///
/// A non-null `archive` must be a live handle, and a non-null `out` valid
/// for writing one `T`.
unsafe fn disc_value<T>(
    archive: *const SsmdArchive,
    disc: usize,
    out: *mut T,
    get: impl FnOnce(&DiscInfo) -> Result<T, SsStatus>,
) -> SsStatus {
    if out.is_null() {
        return SsStatus::NullArgument;
    }
    // SAFETY: the caller guarantees `archive` is null or a live handle.
    let value = unsafe { archive_ref(archive) }
        .and_then(|archive| archive.disc(disc))
        .and_then(get);
    match value {
        // SAFETY: `out` is non-null (checked above), and the caller
        // guarantees it's valid for writing one `T`.
        Ok(value) => unsafe { write_out(out, value) },
        Err(status) => status,
    }
}

/// Writes the disc's name to `out_name`: the name it was archived under,
/// such as `Game (Disc 1).bin`, as UTF-8 ending in a nul byte. Writing the
/// disc as one file uses this name. The string belongs to the archive and
/// stays valid until the archive is freed.
///
/// # Returns
///
/// `SS_STATUS_OK`, `SS_STATUS_NULL_ARGUMENT` if a pointer is null, or
/// `SS_STATUS_DISC_OUT_OF_RANGE`.
///
/// # Safety
///
/// `archive` must be a live handle and `out_name` valid for writing one
/// pointer.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_disc_name(
    archive: *const SsmdArchive,
    disc: usize,
    out_name: *mut *const c_char,
) -> SsStatus {
    // SAFETY: the caller guarantees `archive` is null or a live handle and
    // `out_name` null or valid for writing one pointer.
    unsafe {
        disc_value(archive, disc, out_name, |info| Ok(info.name.as_ptr()))
    }
}

/// Writes the disc's length in bytes to `out_size`: what writing it
/// produces, all its files together.
///
/// # Returns
///
/// `SS_STATUS_OK`, `SS_STATUS_NULL_ARGUMENT` if a pointer is null, or
/// `SS_STATUS_DISC_OUT_OF_RANGE`.
///
/// # Safety
///
/// `archive` must be a live handle and `out_size` valid for writing one
/// `uint64_t`.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_disc_size(
    archive: *const SsmdArchive,
    disc: usize,
    out_size: *mut u64,
) -> SsStatus {
    // SAFETY: the caller guarantees `archive` is null or a live handle and
    // `out_size` null or valid for writing one `u64`.
    unsafe { disc_value(archive, disc, out_size, |info| Ok(info.size)) }
}

/// Writes the disc's collection to `out_collection`: discs of one game
/// share a collection, numbered from 0. 255 means the disc is in none.
///
/// # Returns
///
/// `SS_STATUS_OK`, `SS_STATUS_NULL_ARGUMENT` if a pointer is null, or
/// `SS_STATUS_DISC_OUT_OF_RANGE`.
///
/// # Safety
///
/// `archive` must be a live handle and `out_collection` valid for writing
/// one `uint8_t`.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_disc_collection(
    archive: *const SsmdArchive,
    disc: usize,
    out_collection: *mut u8,
) -> SsStatus {
    // SAFETY: the caller guarantees `archive` is null or a live handle and
    // `out_collection` null or valid for writing one `u8`.
    unsafe {
        disc_value(archive, disc, out_collection, |info| Ok(info.collection))
    }
}

/// Writes whether the disc can only be written as its original files to
/// `out_keeps_layout`: true for a GD-ROM or a disc with sessions, whose
/// CUE sheet only works in that layout.
///
/// # Returns
///
/// `SS_STATUS_OK`, `SS_STATUS_NULL_ARGUMENT` if a pointer is null, or
/// `SS_STATUS_DISC_OUT_OF_RANGE`.
///
/// # Safety
///
/// `archive` must be a live handle and `out_keeps_layout` valid for
/// writing one `bool`.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_disc_keeps_layout(
    archive: *const SsmdArchive,
    disc: usize,
    out_keeps_layout: *mut bool,
) -> SsStatus {
    // SAFETY: the caller guarantees `archive` is null or a live handle and
    // `out_keeps_layout` null or valid for writing one `bool`.
    unsafe {
        disc_value(
            archive,
            disc,
            out_keeps_layout,
            |info| Ok(info.keeps_layout),
        )
    }
}

/// Writes the number of files `layout` (an `SsmdLayout`) cuts the disc
/// into, at least 1, to `out_count`. Files are numbered from 0 in the
/// order they're written.
///
/// # Returns
///
/// * `SS_STATUS_OK`.
/// * `SS_STATUS_NULL_ARGUMENT` if a pointer is null.
/// * `SS_STATUS_DISC_OUT_OF_RANGE`.
/// * `SS_STATUS_INVALID_ARGUMENT` if `layout` isn't an `SsmdLayout`.
/// * `SS_STATUS_SPLIT_REQUIRED` for `SSMD_LAYOUT_JOINED` on a disc that
///   can only be written as files (see `ssmd_disc_keeps_layout`).
/// * `SS_STATUS_NO_TRACK_LAYOUT` for `SSMD_LAYOUT_TRACKS` on a disc that
///   can't be cut per track, such as one with sessions whose tracks share
///   a file (the status's own description lists every reason). Use
///   `SSMD_LAYOUT_ORIGINAL` for it.
///
/// # Safety
///
/// `archive` must be a live handle and `out_count` valid for writing one
/// `size_t`.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_disc_file_count(
    archive: *const SsmdArchive,
    disc: usize,
    layout: u32,
    out_count: *mut usize,
) -> SsStatus {
    // SAFETY: the caller guarantees `archive` is null or a live handle and
    // `out_count` null or valid for writing one `usize`.
    unsafe {
        disc_value(archive, disc, out_count, |info| {
            Ok(info.layout(layout)?.files.len())
        })
    }
}

/// Writes the name of file `file` of the disc, cut as `layout` (an
/// `SsmdLayout`), to `out_name`, as UTF-8 ending in a nul byte. With
/// `SSMD_LAYOUT_ORIGINAL` it is the name the CUE sheet's FILE line gave.
/// The string belongs to the archive and stays valid until the archive is
/// freed.
///
/// # Returns
///
/// * `SS_STATUS_OK`.
/// * `SS_STATUS_NULL_ARGUMENT` if a pointer is null.
/// * `SS_STATUS_DISC_OUT_OF_RANGE` or `SS_STATUS_FILE_OUT_OF_RANGE`.
/// * `SS_STATUS_INVALID_ARGUMENT`, `SS_STATUS_SPLIT_REQUIRED` or
///   `SS_STATUS_NO_TRACK_LAYOUT` for `layout`, as for
///   `ssmd_disc_file_count`.
/// * `SS_STATUS_INVALID_NAME` if an original name can't be used as a file
///   name in a folder: it is empty, has a path separator, a colon or a
///   control character, ends with a dot or a space, or is a Windows device
///   name. The disc can then be written in the other layouts only.
///
/// # Safety
///
/// `archive` must be a live handle and `out_name` valid for writing one
/// pointer.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_disc_file_name(
    archive: *const SsmdArchive,
    disc: usize,
    layout: u32,
    file: usize,
    out_name: *mut *const c_char,
) -> SsStatus {
    // SAFETY: the caller guarantees `archive` is null or a live handle and
    // `out_name` null or valid for writing one pointer.
    unsafe {
        disc_value(archive, disc, out_name, |info| {
            let file = info
                .layout(layout)?
                .files
                .get(file)
                .ok_or(SsStatus::FileOutOfRange)?;
            let name = file.name.as_ref().ok_or(SsStatus::InvalidName)?;
            Ok(name.as_ptr())
        })
    }
}

/// Writes the length in bytes of file `file` of the disc, cut as `layout`
/// (an `SsmdLayout`), to `out_size`.
///
/// # Returns
///
/// * `SS_STATUS_OK`.
/// * `SS_STATUS_NULL_ARGUMENT` if a pointer is null.
/// * `SS_STATUS_DISC_OUT_OF_RANGE` or `SS_STATUS_FILE_OUT_OF_RANGE`.
/// * `SS_STATUS_INVALID_ARGUMENT`, `SS_STATUS_SPLIT_REQUIRED` or
///   `SS_STATUS_NO_TRACK_LAYOUT` for `layout`, as for
///   `ssmd_disc_file_count`.
///
/// # Safety
///
/// `archive` must be a live handle and `out_size` valid for writing one
/// `uint64_t`.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_disc_file_size(
    archive: *const SsmdArchive,
    disc: usize,
    layout: u32,
    file: usize,
    out_size: *mut u64,
) -> SsStatus {
    // SAFETY: the caller guarantees `archive` is null or a live handle and
    // `out_size` null or valid for writing one `u64`.
    unsafe {
        disc_value(archive, disc, out_size, |info| {
            info.layout(layout)?
                .files
                .get(file)
                .map(|file| file.size)
                .ok_or(SsStatus::FileOutOfRange)
        })
    }
}

/// Writes the disc's CUE sheet to `out_sheet`, as UTF-8 ending in a nul
/// byte, with CRLF line endings, and its length without the nul byte to
/// `out_len`. Free it with `ssmd_string_free`.
///
/// The sheet lists the files `layout` (an `SsmdLayout`) cuts the disc
/// into, as `ssmd_disc_file_name` names them.
///
/// # Returns
///
/// * `SS_STATUS_OK`.
/// * `SS_STATUS_NULL_ARGUMENT` if a pointer is null.
/// * `SS_STATUS_DISC_OUT_OF_RANGE`.
/// * `SS_STATUS_INVALID_ARGUMENT`, `SS_STATUS_SPLIT_REQUIRED` or
///   `SS_STATUS_NO_TRACK_LAYOUT` for `layout`, as for
///   `ssmd_disc_file_count`.
///
/// # Safety
///
/// `archive` must be a live handle, and `out_sheet` and `out_len` valid
/// for writing one pointer and one `size_t`.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_disc_cue_sheet(
    archive: *const SsmdArchive,
    disc: usize,
    layout: u32,
    out_sheet: *mut *mut c_char,
    out_len: *mut usize,
) -> SsStatus {
    if out_sheet.is_null() || out_len.is_null() {
        return SsStatus::NullArgument;
    }
    // SAFETY: the caller guarantees `archive` is null or a live handle.
    let archive = match unsafe { archive_ref(archive) } {
        Ok(archive) => archive,
        Err(status) => return status,
    };
    let sheet = match &archive.parsed {
        Parsed::U64(parsed) => cue_sheet(archive, parsed, disc, layout),
        Parsed::U128(parsed) => cue_sheet(archive, parsed, disc, layout),
    };
    /*A CUE sheet is built from names that were nul-free CStrings and
    numbers, so it has no nul byte.*/
    let sheet = match sheet.and_then(|sheet| {
        CString::new(sheet).map_err(|_nul_byte| SsStatus::InternalError)
    }) {
        Ok(sheet) => sheet,
        Err(status) => return status,
    };
    let len = sheet.as_bytes().len();
    // SAFETY: `out_len` is non-null (checked above), and the caller
    // guarantees it's valid for writing one `usize`.
    unsafe { out_len.write(len) };
    // SAFETY: `out_sheet` is non-null (checked above), and the caller
    // guarantees it's valid for writing one pointer.
    unsafe { out_sheet.write(sheet.into_raw()) };
    SsStatus::Ok
}

fn cue_sheet<H: Hashable>(
    archive: &SsmdArchive,
    parsed: &ParsedSSMD<H>,
    disc: usize,
    layout: u32,
) -> Result<String, SsStatus> {
    //Checks `layout` for the disc first.
    archive.disc(disc)?.layout(layout)?;
    let manifest =
        parsed.disc_manifests.get(disc).ok_or(SsStatus::DiscOutOfRange)?;
    let entry = parsed.toc.get(disc).ok_or(SsStatus::DiscOutOfRange)?;
    Ok(match SsmdLayout::try_from(layout)? {
        SsmdLayout::Joined => generate_cue_string(manifest, &entry.filename),
        SsmdLayout::Original => generate_split_cue_string(&manifest.files),
        SsmdLayout::Tracks => {
            let files = track_files(manifest, &entry.filename)
                .map_err(|_problem| SsStatus::NoTrackLayout)?;
            generate_split_cue_string(&files)
        }
    })
}

/// Frees a string from `ssmd_disc_cue_sheet`. A null `string` is ignored.
///
/// # Safety
///
/// A non-null `string` must come from `ssmd_disc_cue_sheet`, not have been
/// freed already, and not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ssmd_string_free(string: *mut c_char) {
    if !string.is_null() {
        // SAFETY: `string` is non-null (checked above), and the caller
        // guarantees it came from `CString::into_raw` in
        // `ssmd_disc_cue_sheet` and isn't used again.
        drop(unsafe { CString::from_raw(string) });
    }
}
