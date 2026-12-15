//! Reading any part of a file in an SSMC archive, as a host reads a file
//! it hasn't extracted.

use std::{collections::VecDeque, fmt};

use crate::{
    archive::ChunkDecompressor,
    ffi::{
        ssmc_archive_ffi::{Parsed, SsmcArchive, Source},
        ffi_status::SsStatus,
    },
    lib_structs::{ChunkLocation, ChunkMap, ParsedSSMC, SSAChunkMeta},
    processing::Hashable,
};

/// The most decoded chunks a reader keeps, and the most bytes they may take
/// together. The next read usually starts in the chunk the last one ended
/// in. The byte limit keeps an archive made with a large window, whose
/// chunks can be megabytes long, from holding many of them.
const CACHED_CHUNKS: usize = 16;
const CACHED_CHUNK_BYTES: usize = 1 << 20;
/// The fewest decoded chunks a reader keeps, whatever their size, so a
/// read split across two large chunks, or a host reading two places in turn,
/// doesn't decode a chunk on every read.
const MIN_CACHED_CHUNKS: usize = 2;

/// Reads one file's bytes from the archive.
struct FileReader<'a, H> {
    /// The file's chunks, in order, end to end from offset 0 (checked when
    /// the archive was parsed).
    chunks: &'a [SSAChunkMeta<H>],
    size: u64,
    chunk_index: &'a ChunkMap<H, ChunkLocation>,
    dictionary: &'a [u8],
    source: &'a Source,

    /// The chunk the last read ended in, where a sequential read starts.
    last_chunk: usize,
    /// Made on the first read.
    decompressor: Option<ChunkDecompressor>,
    /// A read callback's stored bytes of the chunk being decoded, kept so
    /// each chunk doesn't allocate its own.
    scratch: Vec<u8>,
    /// Decoded chunks by their hash and length, least recently used first.
    /// The same data stored twice in a file is decoded once.
    cache: VecDeque<(H, u32, Vec<u8>)>,
    cache_bytes: usize,
}

impl<'a, H: Hashable> FileReader<'a, H> {
    fn new(
        parsed: &'a ParsedSSMC<H>,
        source: &'a Source,
        file: usize,
    ) -> Result<Self, SsStatus> {
        let manifest =
            parsed.manifests.get(file).ok_or(SsStatus::FileOutOfRange)?;
        Ok(Self {
            chunks: &manifest.manifest().chunk_metadata,
            size: manifest.size(),
            chunk_index: &parsed.chunk_index,
            dictionary: &parsed.dictionary,
            source,
            last_chunk: 0,
            decompressor: None,
            scratch: Vec::new(),
            cache: VecDeque::new(),
            cache_bytes: 0,
        })
    }

    /// Hands `put` the file's bytes from `offset`, `length` of them in all,
    /// in order. The caller has checked they're in the file.
    fn read(
        &mut self,
        offset: u64,
        length: usize,
        mut put: impl FnMut(&[u8]),
    ) -> Result<(), SsStatus> {
        // A copy of the reference, so the cache can change while it's walked.
        let chunks = self.chunks;
        let holds = |index: usize| {
            chunks.get(index).is_some_and(|chunk| {
                chunk.offset <= offset
                    && offset < chunk.offset + u64::from(chunk.length)
            })
        };
        /*A host reading in order starts where its last read ended, in the
        same chunk or the next, so those are checked before searching.*/
        let first = if holds(self.last_chunk) {
            self.last_chunk
        } else if holds(self.last_chunk + 1) {
            self.last_chunk + 1
        } else {
            // The chunks lie end to end, so their ends only grow.
            chunks.partition_point(|chunk| {
                chunk.offset + u64::from(chunk.length) <= offset
            })
        };
        let mut position = offset;
        let mut remaining = length;
        for (index, chunk) in chunks.iter().enumerate().skip(first) {
            if remaining == 0 {
                break;
            }
            self.last_chunk = index;
            let data = self.chunk(chunk)?;
            // `position` is in this chunk, so the skip is below its length.
            let skip =
                usize::try_from(position - chunk.offset).unwrap_or(usize::MAX);
            let available = data.get(skip..).ok_or(SsStatus::DamagedData)?;
            let (now, _) = available.split_at(available.len().min(remaining));
            put(now);
            position += now.len() as u64;
            remaining -= now.len();
        }
        // The chunks cover the file, which the caller checked holds the range.
        if remaining == 0 { Ok(()) } else { Err(SsStatus::DamagedData) }
    }

    /// The decoded data of `chunk`, from the cache or read and decoded now.
    fn chunk(&mut self, chunk: &SSAChunkMeta<H>) -> Result<&[u8], SsStatus> {
        /*The chunk read last is the likeliest, and it's at the back. A hit
        moves to the back, so the chunk evicted is the least recently used.*/
        let cached = self.cache.iter().rposition(|(hash, len, _)| {
            *hash == chunk.hash && *len == chunk.length
        });
        if let Some(cached) = cached {
            if let Some(hit) = self.cache.remove(cached) {
                self.cache.push_back(hit);
            }
            return self
                .cache
                .back()
                .map(|(_, _, data)| data.as_slice())
                .ok_or(SsStatus::InternalError);
        }

        let location =
            self.chunk_index.get(&chunk.hash).ok_or(SsStatus::DamagedData)?;
        // The chunk index holds absolute archive offsets.
        let source = self.source;
        let compressed = source.read_into(
            location.offset,
            location.compressed_length as usize,
            &mut self.scratch,
        )?;
        let decompressor = match &mut self.decompressor {
            Some(decompressor) => decompressor,
            empty @ None => {
                empty.insert(ChunkDecompressor::new(self.dictionary)?)
            }
        };
        let data = decompressor.decompress_checked(
            compressed,
            chunk.hash,
            chunk.length as usize,
        )?;

        while self.cache.len() >= CACHED_CHUNKS
            || (self.cache.len() >= MIN_CACHED_CHUNKS
                && self.cache_bytes + data.len() > CACHED_CHUNK_BYTES)
        {
            if let Some((_, _, evicted)) = self.cache.pop_front() {
                self.cache_bytes -= evicted.len();
            }
        }
        self.cache_bytes += data.len();
        self.cache.push_back((chunk.hash, chunk.length, data));
        Ok(self.cache.back().map_or(&[], |(_, _, data)| data.as_slice()))
    }
}

/// A reader borrows its archive for as long as it lives, which C can't
/// express, so the borrow is `'static` here and `ssmc_file_reader_open`'s
/// contract makes the archive outlive it.
enum Reader {
    U64(FileReader<'static, u64>),
    U128(FileReader<'static, u128>),
}

/// A reader of one file's bytes. Get one from `ssmc_file_reader_open` and
/// free it with `ssmc_file_reader_free`, before the archive.
///
/// A reader keeps the data it decoded last, so it may be used by one thread
/// at a time only. Threads reading the same file each open their own.
pub struct SsmcFileReader {
    reader: Reader,
}

impl fmt::Debug for SsmcFileReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SsmcFileReader").finish_non_exhaustive()
    }
}

/// Opens a reader of file `file`'s bytes.
///
/// A reader keeps the last few chunks it decoded, at most about 1 MB, or
/// for an archive made with a window over 128 KB, the last two chunks, each
/// up to four times the window. For an archive opened through a read
/// callback, it also keeps a buffer as large as the largest chunk it has
/// read was stored.
///
/// # Returns
///
/// * `SS_STATUS_OK`, with the reader written to `out_reader`.
/// * `SS_STATUS_NULL_ARGUMENT` if `archive` or `out_reader` is null.
/// * `SS_STATUS_FILE_OUT_OF_RANGE`.
///
/// # Safety
///
/// - `archive` must be a live handle, and must not be freed until the
///   reader has been.
/// - `out_reader` must be valid for writing one pointer.
/// - The reader must be freed with `ssmc_file_reader_free` exactly once.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmc_file_reader_open(
    archive: *const SsmcArchive,
    file: usize,
    out_reader: *mut *mut SsmcFileReader,
) -> SsStatus {
    if out_reader.is_null() {
        return SsStatus::NullArgument;
    }
    // SAFETY: the caller guarantees a non-null `archive` is a live handle,
    // which nothing mutates, and that it isn't freed before the reader made
    // here, so the reference may live as long as the reader, which is all
    // that `'static` is used for.
    let archive: Option<&'static SsmcArchive> = unsafe { archive.as_ref() };
    let Some(archive) = archive else {
        return SsStatus::NullArgument;
    };
    let reader = match &archive.parsed {
        Parsed::U64(parsed) => {
            FileReader::new(parsed, &archive.source, file).map(Reader::U64)
        }
        Parsed::U128(parsed) => {
            FileReader::new(parsed, &archive.source, file).map(Reader::U128)
        }
    };
    match reader {
        Ok(reader) => {
            let handle = Box::into_raw(Box::new(SsmcFileReader { reader }));
            // SAFETY: `out_reader` is non-null (checked above), and the
            // caller guarantees it's valid for writing one pointer.
            unsafe { out_reader.write(handle) };
            SsStatus::Ok
        }
        Err(status) => status,
    }
}

/// Reads `length` bytes of the file into `buffer`, starting `offset` bytes
/// from its start.
///
/// Reading on from where the last read ended is the fastest: the bytes are
/// usually in a chunk the reader already decoded. Each chunk is checked
/// against its hash when it's decoded.
///
/// # Returns
///
/// * `SS_STATUS_OK`.
/// * `SS_STATUS_NULL_ARGUMENT` if `reader` or `buffer` is null.
/// * `SS_STATUS_READ_OUT_OF_RANGE` if the bytes run past the end of the
///   file. Nothing is read.
/// * `SS_STATUS_CANCELLED` or `SS_STATUS_CALLBACK_ERROR` if the archive's
///   read callback returns that.
/// * `SS_STATUS_DAMAGED_DATA` if the stored data doesn't rebuild the bytes.
///
/// On an error after the range check, the start of `buffer` may hold some
/// of the bytes, and the rest of it is unspecified.
///
/// # Safety
///
/// - `reader` must be a live reader, not used by another thread while this
///   runs.
/// - `buffer` must be valid for writing `length` bytes. It needn't be
///   initialized. It must not overlap the archive's memory, and nothing
///   else may read or write it while this runs, the archive's read callback
///   included.
#[unsafe(no_mangle)]
#[expect(
    clippy::double_must_use,
    reason = "cbindgen marks a function SPRITE_SHRINK_MUST_USE in the C \
              header only if it has #[must_use]"
)]
#[must_use]
pub unsafe extern "C" fn ssmc_file_reader_read(
    reader: *mut SsmcFileReader,
    offset: u64,
    length: usize,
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
    let size = match &reader.reader {
        Reader::U64(reader) => reader.size,
        Reader::U128(reader) => reader.size,
    };
    /*Checked before the buffer is touched, so a length past the file is
    refused, never used.*/
    let in_range = u64::try_from(length)
        .ok()
        .and_then(|length| offset.checked_add(length))
        .is_some_and(|end| end <= size);
    if !in_range {
        return SsStatus::ReadOutOfRange;
    }

    /*The bytes are written through the pointer, never through a slice: a
    slice must hold initialized values, which a C buffer, fresh from
    `malloc`, needn't, and no reference to the host's memory is held while
    its read callback runs.*/
    let mut written = 0_usize;
    let put = |bytes: &[u8]| {
        // SAFETY: `buffer` is non-null (checked above) and the caller
        // guarantees it's valid for writing `length` bytes. The reader hands
        // over `length` bytes in all, so `written` stays at most `length`,
        // and an offset within the allocation is below `isize::MAX`.
        let at = unsafe { buffer.add(written) };
        // SAFETY: `at` has `bytes.len()` writable bytes left before the end
        // of the caller's `length`, with no other access during this call
        // (the caller's guarantee), so they can't overlap `bytes`, which
        // the reader owns. Copying writes without reading the destination,
        // so it needn't be initialized.
        unsafe { at.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
        written += bytes.len();
    };
    let read = match &mut reader.reader {
        Reader::U64(reader) => reader.read(offset, length, put),
        Reader::U128(reader) => reader.read(offset, length, put),
    };
    match read {
        Ok(()) => SsStatus::Ok,
        Err(status) => status,
    }
}

/// Frees a reader. A null `reader` is ignored.
///
/// # Safety
///
/// A non-null `reader` must come from `ssmc_file_reader_open`, not have
/// been freed already, and not be used afterwards, nor while this runs.
/// Its archive must still be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ssmc_file_reader_free(reader: *mut SsmcFileReader) {
    if !reader.is_null() {
        // SAFETY: `reader` is non-null (checked above), and the caller
        // guarantees it's a pointer `ssmc_file_reader_open` made with
        // `Box::into_raw`, not freed yet and not used again.
        drop(unsafe { Box::from_raw(reader) });
    }
}
