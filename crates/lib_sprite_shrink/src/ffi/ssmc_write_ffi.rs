//! Writing a file out of an SSMC archive through the host's write
//! callback.

use std::{cell::Cell, ffi::c_void, hash::Hash};

use crate::{
    archive::{ArchiveError, decompress_chunks_with},
    lib_error_handling::SpriteShrinkError,
    ffi::{
        ssmc_archive_ffi::{Parsed, SsmcArchive, Source, archive_ref},
        ffi_status::{FfiError, SsStatus},
    },
    lib_structs::{ParsedSSMC, SSAChunkMeta},
    processing::Hashable,
};

/// Takes the next `length` bytes of the output, in order from its start:
/// the file `ssmc_file_write` is extracting, or the compressed data
/// `ssmc_compressor_compress` makes. `data` is never null. An empty file
/// gets no calls.
///
/// It returns `SS_CALLBACK_STATUS_OK` to go on, or another value to stop
/// the call: `SS_CALLBACK_STATUS_CANCELLED` to cancel it, anything else
/// for an error. It's called on the thread that called the function it was
/// given to.
//
// `Option` so a null pointer from C is a `None` to check, not undefined
// behaviour; cbindgen writes it as a plain function pointer. It spells the
// signature out, as cbindgen doesn't follow an alias inside `Option`.
pub type SsmcWriteFn = Option<unsafe extern "C" fn(
    user_data: *mut c_void,
    data: *const u8,
    length: usize,
) -> i32>;

/// [`SsmcWriteFn`] once checked not to be null.
type WriteCallback = unsafe extern "C" fn(
    user_data: *mut c_void,
    data: *const u8,
    length: usize,
) -> i32;

/// Decompresses file `file` and hands its bytes to `write`, in order.
///
/// Each chunk is checked against its hash before it's handed over, so
/// `write` only gets bytes that match what was archived. On any status but
/// `SS_STATUS_OK`, what was written so far is incomplete and should be
/// deleted.
///
/// `worker_count` is how many threads decompress, 0 for one per core,
/// never more than the file has chunks. Reading the stored data and calling
/// `write` happen on the calling thread.
///
/// # Returns
///
/// * `SS_STATUS_OK`.
/// * `SS_STATUS_NULL_ARGUMENT` if `archive` or `write` is null.
/// * `SS_STATUS_FILE_OUT_OF_RANGE`.
/// * `SS_STATUS_CANCELLED` or `SS_STATUS_CALLBACK_ERROR` if `write`, or the
///   archive's read callback, returns that.
/// * `SS_STATUS_DAMAGED_DATA` if the stored data doesn't rebuild the file.
/// * `SS_STATUS_INTERNAL_ERROR` if a thread can't be started.
///
/// # Safety
///
/// - `archive` must be a live handle.
/// - `write` must be safe to call with `user_data` on the calling thread,
///   and must only read the `length` bytes it's given.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmc_file_write(
    archive: *const SsmcArchive,
    file: usize,
    write: SsmcWriteFn,
    user_data: *mut c_void,
    worker_count: usize,
) -> SsStatus {
    let Some(write) = write else {
        return SsStatus::NullArgument;
    };
    // SAFETY: the caller guarantees a non-null `archive` is a live handle,
    // which nothing mutates; the reference ends with this call.
    let archive = match unsafe { archive_ref(archive) } {
        Ok(archive) => archive,
        Err(status) => return status,
    };
    let written = match &archive.parsed {
        Parsed::U64(parsed) => {
            write_with(
                parsed,
                &archive.source,
                file,
                write,
                user_data,
                worker_count
            )
        }
        Parsed::U128(parsed) => {
            write_with(
                parsed,
                &archive.source,
                file,
                write,
                user_data,
                worker_count
            )
        }
    };
    match written {
        Ok(()) => SsStatus::Ok,
        Err(status) => status,
    }
}

fn write_with<H>(
    parsed: &ParsedSSMC<H>,
    source: &Source,
    file: usize,
    write: WriteCallback,
    user_data: *mut c_void,
    worker_count: usize,
) -> Result<(), SsStatus>
where
    H: Hashable + Hash,
{
    let manifest = parsed.manifests.get(file).ok_or(SsStatus::FileOutOfRange)?;
    let chunks = &manifest.manifest().chunk_metadata;
    // Nothing to decode, so no reason to start the pipeline's threads.
    if chunks.is_empty() {
        return Ok(());
    }

    /*The library passes a callback's error on as its message only. Keep the
    error itself, so its status reaches the host as it was raised: data
    stored past the end of the archive is damaged data, not a callback
    error.*/
    let callback_error = Cell::new(None);
    let keep = |err: FfiError| {
        // The library only needs to know whether it was a cancellation.
        let stand_in = match err {
            FfiError::Cancelled => FfiError::Cancelled,
            _ => FfiError::Callback(-1),
        };
        callback_error.set(Some(err));
        stand_in
    };

    let read_chunks = |chunks: &[SSAChunkMeta<H>]| {
        chunks.iter()
            .map(|chunk| {
                let location = parsed.chunk_index.get(&chunk.hash)
                    .ok_or_else(|| FfiError::MissingChunk(format!("{:?}", chunk.hash)))?;
                // The chunk index holds absolute archive offsets.
                source.read(location.offset, location.compressed_length as usize)
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(keep)
    };
    let write_chunk = |data: &[u8]| {
        // SAFETY: `data` is a live slice of `data.len()` bytes for the
        // call, and never null (a slice's pointer isn't, even when empty).
        // `ssmc_file_write`'s contract makes `write` safe to call with
        // `user_data` on this thread, the one that called it.
        let code = unsafe { write(user_data, data.as_ptr(), data.len()) };
        FfiError::check(code).map_err(keep)
    };

    decompress_chunks_with(
        worker_count,
        &parsed.dictionary,
        chunks,
        read_chunks,
        write_chunk,
    )
    .map_err(|err| match err {
        /*Only a callback's error stands in for the one kept: a worker that
        panics after a callback failed is still reported as the panic.*/
        SpriteShrinkError::Cancelled
        | SpriteShrinkError::Archive(ArchiveError::External(_)) => {
            callback_error.take().map_or_else(|| SsStatus::from(err), SsStatus::from)
        }
        err => SsStatus::from(err),
    })
}
