# SpriteShrink Archive Specification

## 1. Overview

This document specifies the binary layout for the SpriteShrink archive formats. SpriteShrink supports two distinct format types optimized for different use cases:

   1.  **SpriteShrink Multi-Cart (SSMC):** Optimized for collections of discrete files (e.g., ROM sets) with high redundancy.
   2.  **SpriteShrink Multi-Disc (SSMD):** Optimized for optical disc images (CD-ROM based), handling raw sector data, audio tracks, and error correction data.

Both formats use a common **Header** and **Table of Contents (TOC)** structure, diverging at the **Format Data** block.

### Logical Layout
+-----------------------------------+
|          Header (Fixed)           | 36 Bytes
+-----------------------------------+
|      Table of Contents (Var)      | Compressed
+-----------------------------------+
|      Format Data Block (Fixed)    | Size depends on Format ID
+-----------------------------------+
|        ... Data Sections ...      | Pointed to by Format Data
| (Manifests, Indexes, Dictionaries)|
+-----------------------------------+
|          Data Blob(s)             | Compressed chunks/streams
+-----------------------------------+

The metadata comes before the data. Every metadata section must end at or before the start of the stored data. The metadata sections are the header, the TOC, the Format Data and every section in §4: every `FileRegion` in the Format Data except SSMD's `audio_data`, which is stored data. The start of the stored data is:

*   SSMC: `data_offset`.
*   SSMD: the smaller of `audio_data.offset` and `data_offset`. An `audio_data` whose `offset` and `length` are both 0 means the archive has no audio, and then only `data_offset` counts. An empty `audio_data` at any other offset still counts; the reference writer stores it at the end of the metadata.

The metadata sections may be in any order among themselves, and there may be gaps; the reference writer stores them in the order above with none. A reader rejects an archive whose metadata ends past the start of the stored data, before it reads the metadata.

## 2. Common Structures

All multi-byte integers in the fixed-size structures (the File Header, File Region and Format Data blocks) are stored little-endian, and padding bytes are written as zero. The variable-length sections in §4 (TOC, manifests and indexes) are encoded with bitcode 0.6, which also stores integers little-endian. A change of bitcode version therefore counts as a change to the archive format. The dictionary, subheader table, exception data and data blobs are raw bytes.

### 2.1. File Header (Fixed Size: 36 Bytes)

The header appears at offset 0. It identifies the file type, version, and the format used (SSMC vs. SSMD). It points to the Table of Contents and the Format Data block.

| Offset | Type | Field | Description |
| :--- | :--- | :--- | :--- |
| 0 | `[u8; 8]` | `magic_num` | Magic bytes. Default: `b"SSARCHV1"` |
| 8 | `u32` | `file_version` | Archive format version: major in the high 16 bits, minor in the low 16 (e.g., `0x00020001` = 2.1). Readers accept the versions from 2.1 up to their own, and reject an older or newer version or a different major version. Format 2.0, whose disc manifests have no `files`, is no longer read. |
| 12 | `u32` | `file_count` | Total number of files/discs in the archive. |
| 16 | `u16` | `algorithm` | Compression algorithm ID (e.g., 98 = Zstd). |
| 18 | `u8` | `hash_type` | Hash type ID (e.g., 1 = xxhash3_64, 2 = xxhash3_128). |
| 19 | `u8` | `_pad1` | Padding (Zero). |
| 20 | `u16` | `format_id` | **Format Identifier**: <br>`0x0000` = SSMC (Multi-Cart) <br>`0xd541` = SSMD (Multi-Disc) |
| 22 | `[u8; 2]` | `_pad2` | Padding (Zero). |
| 24 | `u32` | `enc_toc_offset` | Offset to the start of the compressed TOC. |
| 28 | `u32` | `enc_toc_length` | Length of the compressed TOC in bytes. |
| 32 | `u32` | `format_data_offset` | Offset to the start of the **Format Data Block**. |

### 2.2. File Region

A helper struct used within the Format Data blocks to define absolute positions of sections.

| Type | Field | Description |
| :--- | :--- | :--- |
| `u64` | `offset` | Absolute byte offset. |
| `u64` | `length` | Length in bytes. |
   
---

## 3. Format Data Blocks

The `format_data_offset` in the header points to one of the following structures, depending on the `format_id`.

### 3.1. SSMC Format Data (`format_id = 0x0000`)

Used for standard file archives.

| Type | Field | Description |
| :--- | :--- | :--- |
| `FileRegion` | `enc_manifest` | Location of the compressed File Manifest. |
| `FileRegion` | `data_dictionary` | Location of the compression dictionary. |
| `FileRegion` | `enc_chunk_index` | Location of the compressed Chunk Index. |
| `u64` | `data_offset` | Absolute offset where the Chunk Data Blob begins. |

### 3.2. SSMD Format Data (`format_id = 0xd541`)

Used for optical disc images.

| Type | Field | Description |
| :--- | :--- | :--- |
| `FileRegion` | `enc_disc_manifest` | Location of the compressed Disc Manifest. |
| `FileRegion` | `data_dictionary` | Location of the compression dictionary. |
| `FileRegion` | `enc_chunk_index` | Location of the Data Chunk Index (for data tracks). |
| `FileRegion` | `enc_audio_index` | Location of the Audio Block Index (for CD-DA). |
| `FileRegion` | `enc_excep_index` | Location of the Exception Index (ECC/EDC overrides). |
| `FileRegion` | `subheader_table` | Location of the Subheader dedup table. |
| `FileRegion` | `exception_data` | Location of raw exception data blob. |
| `FileRegion` | `audio_data` | Location of FLAC-compressed audio blob. |
| `u64` | `data_offset` | Absolute offset where the Data Chunk Blob begins. |

---

## 4. Section Details

### 4.1. Table of Contents (TOC)

A serialized vector containing basic metadata for listing archive contents without decoding full manifests.

*   **SSMC:** `Vec<SSMCTocEntry>`
  struct SSMCTocEntry {
      filename: String,
      uncompressed_size: u64,
  }
*   **SSMD:** `Vec<SSMDTocEntry>`
  struct SSMDTocEntry {
      filename: String,
      collection_id: u8, // Group ID for multi-disc sets, 0-254; 255 = none
      uncompressed_size: u64,
  }

Each `filename` is the name extraction gives the file, so it must be a single file name that every supported platform accepts. Writers must not store, and readers reject, a name that:

*   is empty, `.` or `..`
*   contains `/`, `\`, `:` or a control character (Unicode category Cc)
*   ends with `.` or a space
*   is a Windows device name (`CON`, `PRN`, `AUX`, `NUL`, `COM0`-`COM9`, `LPT0`-`LPT9`, or `COM`/`LPT` followed by `¹`, `²` or `³`), in any case and with or without an extension or trailing spaces before it


### 4.2. SSMC Manifests & Indexes

*   **File Manifest:** Serialized `Vec<FileManifestParent<H>>`.
  struct FileManifestParent<H> {
      chunk_count: u64,
      chunk_metadata: Vec<SSAChunkMeta<H>>,
  }

  struct SSAChunkMeta<H> {
      hash: H,
      offset: u64,
      length: u32,
  }

  A file's chunks are listed in file order and lie end to end: the first starts at `offset` 0, and each later one starts at the previous one's `offset + length`. `chunk_count` equals the number of chunks listed. The manifests are in table of contents order, one per entry, and each entry's `uncompressed_size` equals the sum of its file's chunk lengths.
*   **Chunk Index:** Serialized `Vec<(H, ChunkLocation)>`, one entry per unique chunk.
  struct ChunkLocation {
      offset: u64,           // Relative to data_offset
      compressed_length: u32,
  }

### 4.3. SSMD Disc Manifests

SSMD uses a complex manifest to reconstruct CD sectors.

*   **Disc Manifest:** Serialized `Vec<DiscManifest<H>>`.
  struct DiscManifest<H> {
      files: Vec<DiscFile>,               // CUE sheet layout (at least one file)
      lba_map: Vec<(u32, u32)>,           // Logical Block Address mapping
      rle_sector_map: RleSectorMap,       // Run-Length Encoded Sector Types
      audio_block_map: Vec<ContentBlock<H>>, // CD-DA Audio tracks
      data_stream_layout: Vec<DataChunkLayout<H>>, // Mode1/Mode2 Data tracks
      subheader_index: Vec<SubHeaderEntry>, // CD-XA Subheaders
      disc_exception_index: Vec<(u32, u32)>, // Index into Exception table
      integrity_hash: u64,                // XXH3-64 of the whole disc
  }

  struct DiscFile {
      name: String,          // File name from the CUE sheet's FILE line
      sector_count: u32,     // Length in 2352-byte sectors
      tracks: Vec<DiscTrack>,
  }

  struct DiscTrack {
      number: u8,
      track_type: TrackType, // Audio, Mode1_2352 or Mode2_2352
      indices: Vec<DiscIndex>,
      pregap: u32,           // PREGAP sectors not in the file; 0 = none
      postgap: u32,          // POSTGAP sectors not in the file; 0 = none
      area: DiscArea,        // SingleDensity or HighDensity (GD-ROM)
  }

  struct DiscIndex {
      number: u8,
      sector: u32,           // Sectors from the start of its file
  }

*   **Gaps and areas:** `pregap` and `postgap` come from the CUE sheet's
    PREGAP and POSTGAP commands. Their sectors aren't in any file, so they
    add nothing to the sector map; the sector headers after them jump, and
    `lba_map` records the jump. `area` is `HighDensity` for the tracks of a
    GD-ROM's high-density area (the sheet's `REM HIGH-DENSITY AREA`, which
    starts at sector 45000) and `SingleDensity` otherwise, including every
    track of a CD. Other CUE commands (FLAGS, CATALOG, ISRC, CD-Text, other
    REM lines) aren't stored.

*   **Integrity hash:** `integrity_hash` is the XXH3-64 (default seed, 0) 
    of the disc as extracted: every 2,352-byte sector of every file, files 
    in order, as if joined into one image. PREGAP and POSTGAP sectors aren't
    in a file and aren't hashed. It's 64 bits whatever the header's
    `hash_type`, which applies only to chunk and block hashes. A reader
    checks it after rebuilding the disc; a mismatch means the archive is
    damaged or a sector was rebuilt wrongly.

*   **File layout:** `files` lists the source CUE sheet's files, with
    at least one; a disc with none is damaged. A reader rebuilds the CUE
    sheet from `files`, joining the files into one image and moving each
    file's indices to where it starts. (`files` was added in format 2.1;
    2.0 manifests lacked it and are no longer read.)

*   **Sector Types:**
    Common types include `Audio` (2352 bytes), `Mode1` (2048 bytes data), `Mode2Form1`, `Mode2Form2`.
    A writer stores a data sector as a plain type only if a reader rebuilding it (sync, a header numbered from `lba_map`, the mode byte, EDC, and ECC except for Form 2) gets back every byte; any other data sector is stored as the matching exception type, which keeps those bytes in `exception_data`. A sector whose mode byte is neither 1 nor 2 (Mode 0 with data, or no defined mode) is stored as `Mode1Exception` (`PregapMode1Exception` in a pregap): an exception keeps every byte outside the user data and the reserved bytes, so any 2352 bytes rebuild exactly.

*   **Streams vs Blocks:**
    *   **Data (Mode1/Mode2):** Stored as a deduplicated stream of chunks (`data_stream_layout`), reconstructed using the `chunk_index`.
    *   **Audio:** Stored as deduplicated blocks, each compressed with FLAC, referenced by `audio_block_map` and `enc_audio_index`. Each `ContentBlock` records its own sector count. The reference writer uses 16 sectors per block, with a shorter last block where a run of audio sectors ends.
    *   **Storage order:** Readers find each chunk and block through its index, and must not rely on the order they are stored in. The reference writer stores each of the two blobs in the order the discs use them: it scores each disc by how many times its chunks (or blocks) are used across all discs, takes the discs from the highest score, and stores each chunk or block where it is first used. Extracting a disc then reads each blob mostly forward.

### 4.4. Size Limits

Lengths and counts in an archive are untrusted: a reader sizes buffers from them before it can check the data. A writer must stay within these limits, and a reader rejects an archive that doesn't, when it parses the prefix and before it allocates anything sized by the value.

| Value | Limit | Why |
| :--- | :--- | :--- |
| `SSAChunkMeta.length` (SSMC) | at most 16,777,216 bytes (16 MiB, `MAX_CHUNK_LEN`) | the chunker's largest chunk: four times its largest average window |
| `DataChunkLayout.uncomp_len` (SSMD) | at most 16,777,216 bytes (`MAX_CHUNK_LEN`) | same chunker |
| `ContentBlock.sector_count` | at most 1,024 sectors (2,408,448 bytes, `MAX_AUDIO_BLOCK_SECTORS`) | the reference writer uses 16; the rest is room to change that without a format change |
| `ContentBlock.start_sector + sector_count` | at most the disc's sector count (the sum of `rle_sector_map`) | a block must lie inside its disc |
| A disc's `files` (SSMD) | 1 to 99 files (`MAX_DISC_FILES`) | every writer stores the CUE sheet's files, and readers rebuild the sheet from them and open a file for each when extracting |
| A disc's sector count (the sum of `rle_sector_map`) | at most 549,150 sectors (`MAX_DISC_SECTORS`) | a GD-ROM's size, larger than a 99-minute CD's 450,000 |
| `SSAChunkMeta.offset` (SSMC) | the previous chunk's `offset + length`, starting at 0 | readers pick chunks by offset, so a gap or overlap returns the wrong bytes |
| `FileManifestParent.chunk_count` and the TOC's `uncompressed_size` (SSMC) | the number of chunks listed, and the sum of their lengths | they repeat what the chunk list already says |
| The end (`offset + length`) of every metadata section | at most the start of the stored data (§1) | the metadata comes before the data, so one damaged length or offset is caught before the metadata is read |

Each stored item must also decode to exactly the length its record gives: an SSMC chunk to its `length`, an SSMD data chunk to its `uncomp_len`, and an audio block to `sector_count` × 2352 bytes. A reader stops decoding one byte past that length and rejects the item, so a damaged or hostile frame can't make it decode more. Every `ChunkLocation` must lie inside the file: `offset` (made absolute by adding `data_offset`, or `audio_data`'s offset for an audio block) plus `compressed_length` must not exceed the file's length. The host, which reads the file, checks this before allocating.

These limits don't change the format: every archive the reference writer has produced is within them.

The metadata sections (the TOC, the manifests and the indexes) are bitcode-encoded, and bitcode packs small values tightly: a field whose values fit in one bit takes one bit, then is widened to its full type when decoded. A legitimate archive's metadata needs a few times its encoded size in memory while it's decoded, since chunk hashes don't pack. Crafted metadata whose fields are all zero can need about 120 times its encoded size. The growth is in proportion to the metadata, which can't be larger than the file, so a reader that must bound its memory should bound the size of the archives it opens.

## 5. Read Logic Summary

1.  **Read Header (0-36 bytes)**.
2.  Check `format_id`.
3.  Read **Format Data** at `format_data_offset`. Cast to `SSMCFormatData` or `SSMDFormatData` based on ID.
    *   Check that every metadata section ends at or before the start of the stored data (§1). Reject the archive if one doesn't, before reading any other section.
4.  **To List Files:**
    *   Go to `enc_toc_offset`, read `enc_toc_length` bytes.
    *   Decompress/Deserialize to get file list.
5.  **To Extract File (SSMC):**
    *   Read **Format Data** at `format_data_offset`. Cast to `SSMCFormatData`.
    *   Read `enc_manifest`, `data_dictionary`, `enc_chunk_index` using offsets/lengths from Format Data.
    *   Reconstruct file by iterating manifest chunks and fetching from `data_offset`.
6.  **To Extract Disc (SSMD):**
    *   Read **Format Data** at `format_data_offset`. Cast to `SSMDFormatData`.
    *   Read `enc_disc_manifest`, `enc_audio_index`, etc.
    *   Reconstruct CD sectors by traversing `rle_sector_map`.
    *   If Sector is Data: Fetch chunks from `data_offset`.
    *   If Sector is Audio: Fetch block from `audio_data`, decode FLAC.
    *   Apply Exceptions (ECC/EDC) from `exception_data` if needed.

## 6. Reference Implementation

The functions below write and read the layout in this document. They are the reference implementation: a host that writes or reads archives another way must produce and accept the same bytes.

| Format | Writes the prefix | Reads the prefix |
| :--- | :--- | :--- |
| SSMC | `sprite_shrink::build_ssmc_prefix` | `sprite_shrink::parse_ssmc_prefix` |
| SSMD | `sprite_shrink_cd::build_ssmd_prefix` | `sprite_shrink_cd::parse_ssmd_prefix` |

The **prefix** is every byte from offset 0 up to the Format Data's `metadata_prefix_end()`: the header, TOC, Format Data and every section in §4. The writers return it, and the host appends the compressed data after it. For SSMC that is the chunk data blob. For SSMD it is the audio blob, then the data chunk blob. The readers check every section's offset and length against the end of the bytes they're given.

A host that reads the header and Format Data first, to learn how many bytes to read, can use `sprite_shrink::parse_file_header`, then `sprite_shrink::parse_ssmc_format_data` (SSMC) or `sprite_shrink_cd::parse_ssmd_format_data` (SSMD), then `metadata_end(&header)` on the Format Data: the furthest end of the sections the reader parses. It returns an error if that end is past the start of the stored data (§1). For an archive the reference writer made, it equals `metadata_prefix_end()`. Readers should still use `metadata_end`: with `metadata_prefix_end()`, a damaged `data_offset` (SSMC) or `audio_data.offset` (SSMD) could make them read the whole archive. The fixed-size structures convert to and from their on-disk bytes with `to_le_bytes` and `from_le_bytes` on `FileHeader`, `SSMCFormatData` and `SSMDFormatData`.

C hosts don't build or parse the prefix themselves. To write an archive, they compress through a handle (`ssmc_compressor_new` in `sprite_shrink.h`, `ssmd_compressor_new` in `sprite_shrink_cd.h`), and `ssmc_compressor_compress` or `ssmd_compressor_compress` returns the prefix in `SsCompressed`, after passing the compressed data to the host's write callback. To read an archive, they open it as a handle (`ssmc_archive_open_memory` or `ssmc_archive_open_reader` in `sprite_shrink.h`, `ssmd_archive_open_memory` or `ssmd_archive_open_reader` in `sprite_shrink_cd.h`), which reads the header, Format Data and prefix and hides the hash width.
