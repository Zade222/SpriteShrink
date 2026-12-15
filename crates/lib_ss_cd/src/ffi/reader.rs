//! Reading a disc's sectors in any order, as an emulator streams a disc.

use std::fmt::Display;

use sprite_shrink::{ChunkLocation, Hashable, ffi::SsStatus};

use crate::{
    disc_reader::{DiscReconstructor, SECTOR_LEN},
    ffi::{
        archive::{Parsed, SsmdArchive, Source},
        status::FfiError,
    },
    lib_structs::ParsedSSMD,
};

/// Reads stored data through the archive's source.
type StoredRead =
    Box<dyn Fn(ChunkLocation) -> Result<Vec<u8>, FfiError> + Send>;

/// A reader borrows its archive for as long as it lives, which C can't
/// express, so the borrow is `'static` here and `ssmd_disc_reader_open`'s
/// contract makes the archive outlive it.
#[derive(Debug)]
enum Reader {
    U64(DiscReconstructor<'static, u64, StoredRead, FfiError>),
    U128(DiscReconstructor<'static, u128, StoredRead, FfiError>),
}

/// A reader of one disc's sectors. Get one from `ssmd_disc_reader_open`
/// and free it with `ssmd_disc_reader_free`, before the archive.
///
/// A reader keeps the data it decoded last, so it may be used by one
/// thread at a time only. Threads reading the same disc each open their
/// own.
#[derive(Debug)]
pub struct SsmdDiscReader {
    reader: Reader,
}

fn open_with<H>(
    parsed: &'static ParsedSSMD<H>,
    source: &'static Source,
    disc: usize,
) -> Result<DiscReconstructor<'static, H, StoredRead, FfiError>, SsStatus>
where
    H: Hashable + Display + Copy + Eq,
{
    let manifest =
        parsed.disc_manifests.get(disc).ok_or(SsStatus::DiscOutOfRange)?;
    let read_stored: StoredRead = Box::new(|location: ChunkLocation| {
        source.read(location.offset, location.compressed_length as usize)
    });
    Ok(DiscReconstructor::new(
        manifest,
        &parsed.indices,
        &parsed.data_dictionary,
        read_stored,
        &parsed.exception_blob,
        &parsed.subheader_table,
    )?)
}

/// Opens a reader of disc `disc`'s sectors.
///
/// Opening builds tables with an entry for each of the disc's sectors,
/// about 20 bytes a sector: some 7 MB for an 80-minute CD, 11 MB for a
/// GD-ROM.
/// Reading keeps the last audio block and the last few data chunks decoded:
/// at most about 1 MB, or for an archive made with a window over 128 KB, the
/// last two chunks, each up to four times the window.
///
/// # Returns
///
/// * `SS_STATUS_OK`, with the reader written to `out_reader`.
/// * `SS_STATUS_NULL_ARGUMENT` if `archive` or `out_reader` is null.
/// * `SS_STATUS_DISC_OUT_OF_RANGE`.
/// * `SS_STATUS_DAMAGED_DATA` if the disc's layout is damaged, or its
///   files don't add up to the disc, so its sectors couldn't be numbered
///   by file.
///
/// # Safety
///
/// - `archive` must be a live handle, and must not be freed until the
///   reader has been.
/// - `out_reader` must be valid for writing one pointer.
/// - The reader must be freed with `ssmd_disc_reader_free` exactly once.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_disc_reader_open(
    archive: *const SsmdArchive,
    disc: usize,
    out_reader: *mut *mut SsmdDiscReader,
) -> SsStatus {
    if out_reader.is_null() {
        return SsStatus::NullArgument;
    }
    // SAFETY: the caller guarantees a non-null `archive` is a live handle,
    // which nothing mutates, and that it isn't freed before the reader made
    // here, so the reference may live as long as the reader, which is all
    // that `'static` is used for.
    let archive: Option<&'static SsmdArchive> = unsafe { archive.as_ref() };
    let Some(archive) = archive else {
        return SsStatus::NullArgument;
    };
    /*Through `disc`, so the reader opens the same discs the other
    functions describe. A disc without files, or with names that can't be
    file names, is read by its sector numbers alone, which still hold.*/
    match archive.disc(disc) {
        Ok(info) if info.unsplittable == Some(SsStatus::DamagedData) => {
            return SsStatus::DamagedData;
        }
        Ok(_) => {}
        Err(status) => return status,
    }
    let reader = match &archive.parsed {
        Parsed::U64(parsed) => {
            open_with(parsed, &archive.source, disc).map(Reader::U64)
        }
        Parsed::U128(parsed) => {
            open_with(parsed, &archive.source, disc).map(Reader::U128)
        }
    };
    match reader {
        Ok(reader) => {
            let handle = Box::into_raw(Box::new(SsmdDiscReader { reader }));
            // SAFETY: `out_reader` is non-null (checked above), and the
            // caller guarantees it's valid for writing one pointer.
            unsafe { out_reader.write(handle) };
            SsStatus::Ok
        }
        Err(status) => status,
    }
}

/// Reads `count` sectors of the disc into `buffer`, from `first_sector`,
/// counted from the start of the disc from 0. Each sector is 2352 bytes,
/// as the disc's BIN files hold it. The disc has `ssmd_disc_size` / 2352
/// sectors.
///
/// For a disc stored as several files, a sector of file `n` is numbered
/// from the sum of the earlier files' `ssmd_disc_file_size`, divided by
/// 2352.
///
/// Reading in order is the fastest: the sector after the last one read is
/// usually in data the reader already decoded.
///
/// # Returns
///
/// * `SS_STATUS_OK`.
/// * `SS_STATUS_NULL_ARGUMENT` if `reader` or `buffer` is null.
/// * `SS_STATUS_READ_OUT_OF_RANGE` if the sectors run past the end of
///   the disc. Nothing is read.
/// * `SS_STATUS_CANCELLED` or `SS_STATUS_CALLBACK_ERROR` if the
///   archive's read callback returns that.
/// * `SS_STATUS_DAMAGED_DATA` if the stored data doesn't rebuild a
///   sector.
///
/// On an error after the range check, the sectors before the failed one
/// are in `buffer`, and the rest of it is unspecified.
///
/// # Safety
///
/// - `reader` must be a live reader, not used by another thread while
///   this runs.
/// - `buffer` must be valid for writing `count` * 2352 bytes. It needn't be
///   initialized. It must not overlap the archive's memory, and nothing
///   else may read or write it while this runs, the archive's read
///   callback included.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_CD_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmd_disc_reader_read(
    reader: *mut SsmdDiscReader,
    first_sector: u32,
    count: usize,
    buffer: *mut u8,
) -> SsStatus {
    if buffer.is_null() {
        return SsStatus::NullArgument;
    }
    // SAFETY: the caller guarantees a non-null `reader` is a live reader
    // that no other thread uses during this call, so this is the only
    // reference to it while the call lasts.
    let Some(reader) = (unsafe { reader.as_mut() }) else {
        return SsStatus::NullArgument;
    };
    let sector_count = match &reader.reader {
        Reader::U64(reader) => reader.sector_count(),
        Reader::U128(reader) => reader.sector_count(),
    };
    /*Checked before the buffer is touched, so a count too large for the
    buffer's length to be computed is refused, never used.*/
    let in_range = (first_sector as usize)
        .checked_add(count)
        .is_some_and(|end| end <= sector_count);
    if !in_range {
        return SsStatus::ReadOutOfRange;
    }

    /*Each sector is written through the pointer, never through a slice:
    a slice must hold initialized values, which a C buffer, fresh from
    `malloc`, needn't, and no reference to the host's memory is held while
    its read callback runs.*/
    let out = buffer.cast::<[u8; SECTOR_LEN]>();
    // In range, so no sector number past `first_sector` overflows.
    for (i, sector_idx) in (first_sector..).take(count).enumerate() {
        let sector = match &mut reader.reader {
            Reader::U64(reader) => reader.get_sector_data(sector_idx),
            Reader::U128(reader) => reader.get_sector_data(sector_idx),
        };
        let sector = match sector {
            Ok(sector) => sector,
            Err(err) => return err.into(),
        };
        // SAFETY: `buffer` is non-null (checked above), and the caller
        // guarantees it's valid for writing `count` * 2352 bytes. `i` is
        // below `count`, so sector `i` starts inside that allocation, at an
        // offset of at most the disc's length, far below `isize::MAX`.
        let slot = unsafe { out.add(i) };
        // SAFETY: `slot` is sector `i` of `buffer`, valid for writing 2352
        // bytes with no other access during this call (the caller's
        // guarantee). `[u8; 2352]` has an alignment of 1, so any byte
        // pointer is aligned for it. `write` neither reads nor drops what
        // was there, so the memory needn't be initialized.
        unsafe { slot.write(sector) };
    }
    SsStatus::Ok
}

/// Frees a reader. A null `reader` is ignored.
///
/// # Safety
///
/// A non-null `reader` must come from `ssmd_disc_reader_open`, not have
/// been freed already, and not be used afterwards, nor while this runs.
/// Its archive must still be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ssmd_disc_reader_free(reader: *mut SsmdDiscReader) {
    if !reader.is_null() {
        // SAFETY: `reader` is non-null (checked above), and the caller
        // guarantees it's a pointer `ssmd_disc_reader_open` made with
        // `Box::into_raw`, not freed yet and not used again.
        drop(unsafe { Box::from_raw(reader) });
    }
}
