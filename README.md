# SpriteShrink: Efficient ROM Deduplication and Archiving

SpriteShrink is a CLI utility for managing collections of retro game ROMs. By employing data deduplication across various file versions (e.g., regional variants, revisions), it achieves higher compression ratios than conventional methods, reducing storage for each multi variant game.

It also includes `lib_sprite_shrink`, a Rust library for integration into applications like emulators or frontends, enabling direct ROM extraction from archives.

---

## Features

* **Content-Defined Deduplication**: Uses the FastCDC algorithm to analyze multiple files in order to identify and eliminate shared byte data, storing only unique copies. This is achieved using the **FastCDC** content-defined chunking algorithm.
* **High Compression Ratios**: Achieves superior space savings by leveraging shared dictionary compression with **Zstandard** in addition to the deduplication.
* **Flexible Archiving**: Consolidates deduplicated data into a single, highly compressed archive file.
* **Parameter Auto-Tuning**: Automatically tunes chunking and compression parameters to find an optimal balance between compression speed and file size.
* **Data Integrity**: Before an archive is written, every file or disc is rebuilt from its deduplicated chunks and checked against the original, so a hash collision stops the run instead of producing a bad archive. The archive stores an **XXH3** hash of every chunk (64- or 128-bit), and of every disc in optical mode; extraction and `--verify` check them, so damage since the archive was made is reported rather than extracted.
* **Metadata Inspection**: View a list of all files contained within an archive, along with their original filenames, sizes and indices.
* **Precise Extraction**: Extract one or more specific files from an archive by index.
* **Developer-Friendly Library**: A dedicated Rust library (`lib_sprite_shrink`) exposes core functionalities for easy integration into third-party applications.
* **Cross-Platform Compatibility**: Fully functional on 64-bit Linux, macOS, and Windows on x86-64 and AArch64 architectures.
* **Resource Control**: Options to limit CPU thread usage and enable a low-memory mode for resource-constrained environments.

---

## Intended Use Cases and Limitations

SpriteShrink is specifically designed for collections of files that are relatively small and share portions of data. The ideal use case is managing variant versions of a single game in your library or multi-disc games that contain duplicate data.

While it is technically capable of processing any file type, it is **not recommended** for:
* **Files with Little Redundancy**: Collections of files that do not share common data (e.g., a directory of unrelated documents or videos).
* **Encrypted or Pre-compressed Files**: Games that internally use their own compression, have a significant amount of encrypted data or contain a large amount of compressed video data.

The tool's content-defined chunking and deduplication algorithms provide the most benefit when byte-level similarities exist across multiple files, which is common in ROM sets with different regional versions and revisions.

**However**, despite these limitations, SpriteShrink shines in specific scenarios, such as multi-disc games. I have tested it specifically on my copy of Final Fantasy 7 which is three discs. Despite being one contiguous game across the three discs, there is a fair amount of assets used across all the discs that are duplicated should the player return to earlier parts of the game. Even though the discs differ, SpriteShrink achieved a 1:2 compression ratio on my copy—outperforming CHD and standard zstd archiving. So in the end the SpriteShrink size is smaller than what CHD with cdzs or a tar file using zstd at compression level 19 could manage.

---

## The .ssmc and .ssmd File Format

SpriteShrink uses custom archive formats called **SpriteShrink Multi-Cart (`.ssmc`)** or **SpriteShrink Multi-Disk (`.ssmd`)**. These formats are specifically designed for the efficient storage of file collections with a high degree of redundant data, such as ROM sets with multiple regional versions or revisions.

By using content-defined chunking and deduplication, the `.ssmc` and `.ssmd` format stores each unique piece of data only once, leading to significant storage savings compared to traditional compression tools.

A complete technical document detailing the binary layout, data structures, and design principles of the format is available for developers and enthusiasts.

[**Read the full archive file specification**](./File_Specification/SPECIFICATION.md)

---

## How It Works

The compression process follows a multi-stage pipeline to ensure maximum efficiency:

1.  **Chunking**: Input files are broken down into variable-sized chunks using the **FastCDC** content-defined chunking algorithm. This method ensures that identical segments of data produce identical chunks, regardless of their position in a file.
2.  **Deduplication**: Each chunk is hashed using **XXH3**, and only one copy of each unique chunk is kept. This significantly reduces redundancy across multiple files.
3.  **Verification**: Each file is rebuilt from the unique chunks and checked against a **XXH3-128** hash of the original, taken while it was chunked, so a hash collision stops the run before anything is written. In optical mode each disc is checked against an **XXH3-64** hash of the whole disc instead, which is stored in the archive and checked again on extraction.
4.  **Dictionary Training**: A compression dictionary is trained on a sample of the unique data chunks taken from across all of them, sized to the dictionary (or on every chunk with `--dictionary-training full`). This dictionary helps the Zstandard compression algorithm achieve better ratios on the specific data being archived.
5.  **Compression**: The unique data chunks are compressed in parallel using the generated dictionary.
6.  **Archiving**: The compressed chunks, file manifest, and header are serialized and written to a final archive file.

---

## Getting Started

### Installation

Pre-compiled binaries for supported platforms will be made available on the [releases page](https://github.com/Zade222/SpriteShrink/releases). I currently do not have access to a Mac based machine so I am currently only providing 64-bit x86-64 binaries for Linux and Windows. If you want to help with Mac efforts feel free to contribute!

Alternatively, you can build SpriteShrink from source.

### Building from Source (for Developers)

To build SpriteShrink from source, you will need the [Rust toolchain](https://www.rust-lang.org/tools/install), version 1.95 or newer.

1.  **Clone the repository:**

    ```bash
    git clone https://github.com/Zade222/SpriteShrink.git
    cd sprite_shrink
    ```

2.  **Install OS-specific build tools:**

    * **Linux/Unix-like systems (including WSL)**: `build-essential` (Debian/Ubuntu), "Development Tools" group (RHEL-based), or `base-devel` (Arch Linux).
    * **macOS**: Xcode Command Line Tools (`xcode-select --install`).
    * **Windows**: Microsoft Visual C++ Build Tools (available as part of Visual Studio or standalone).

3.  **Build the project:**

    ```bash
    cargo build --release
    ```

    The executable will be located in `target/release/sprite_shrink` (or `sprite_shrink.exe` on Windows).

---

### Cross Compiling for Specific Hardware

1.  **Clone the repository:**

    ```bash
    git clone https://github.com/Zade222/SpriteShrink.git
    cd sprite_shrink
    ```

2.  **Install OS-specific build tools:**

    * **Linux/Unix-like systems (including WSL)**: `build-essential` (Debian/Ubuntu), "Development Tools" group (RHEL-based), or `base-devel` (Arch Linux).
    * **macOS**: Xcode Command Line Tools (`xcode-select --install`).
    * **Windows**: Microsoft Visual C++ Build Tools (available as part of Visual Studio or standalone).

3. **Download and prepare platform specific toolchain**
    This changes from platform to platform. Please consult the toolchain documentation you intend to use to have everything prepared.

4. **Add Rustup Target**
    Depending on the hardware of your target this will differ.
    For armv7 linux it's as follows:

    ```bash
    rustup target add armv7-unknown-linux-gnueabihf
    ```

    For a 64-bit ARM target for Linux:

    ```bash
    rustup target add aarch64-unknown-linux-gnu
    ```

5.  **Build the project:**
    The linker rust flag will depend on where you have the linker stored. Specify the path to the gcc binary. Normally this will not need to be explicitly set expect for unique targets. For example for the RG35XX Plus/H/2024 Toolchain that will be as follows:

    # Generic Template
    ```RUSTFLAGS="-C linker=/path/to/your/toolchain/bin/target-gcc" cargo build --target <your-target-triple> --release```

    # Example for RG35XX Plus/H
    ```RUSTFLAGS="-C linker=aarch64-buildroot-linux-gnu_sdk-buildroot/bin/aarch64-buildroot-linux-gnu-gcc" cargo build --target aarch64-unknown-linux-gnu --release```

---

## Usage

SpriteShrink is a command-line interface (CLI) tool. All interactions are done via flags and arguments.

### Basic Commands

* **Compress Files**:
    Compress a directory of files into a new `.ssmc` archive:

    ```bash
    ./sprite_shrink -i ./path/to/files/directory -o ./output/my_collection.ssmc
    ```

* **Extract Files**:
    First, list the contents of an `.ssmc` archive to find the file indices:

    ```bash
    ./sprite_shrink -i ./output/my_collection.ssmc -m
    ```

    Then, extract specific files by their index (e.g., extract index 1 and 3):

    ```bash
    ./sprite_shrink -i ./output/my_collection.ssmc -o ./extracted_files/ -e 1,3
    ```

* **Verify an Archive**:
    Check that an archive is undamaged, for example after copying it, without extracting it:

    ```bash
    ./sprite_shrink -i ./output/my_collection.ssmc -v
    ```

---

## Command-Line Arguments

Here's a quick reference for the main arguments:

| Short Flag | Long Flag             | Description                                                                              | Default       |
| :---       | :---                  | :---                                                                                     | :---          |
| `-i`       | `--input`             | Path to a file or directory for input. Can be specified multiple times.                  | Required      |
| `-o`       | `--output`            | Path for the output archive (compression) or directory (extraction). The archive gets `.ssmc` (`.ssmd` in optical mode) unless its name already ends in it: `roms` and `roms.ssmc` both give `roms.ssmc`, `roms.v2` gives `roms.v2.ssmc`. | Mode Dependent|
| `-l`       | `--list`              | Activates file list mode. Lists archive contents in a plain text table. Used with `-i` (input archive).| N/A           |
| `-m`       | `--metadata`          | Activates metadata mode. Lists archive contents in json format. Used with -i (input archive).| `false`       |
| `-e`       | `--extract`           | Specifies file indices to extract (e.g., `1,3,5-7`). Requires `-o` and `-i`.             | N/A           |
| `-v`       | `--verify`            | Activates verify mode. Decodes every entry in an archive given with `-i` and checks it against the archive's stored hashes, writing nothing. Can't be used with `-o`, `-l`, `-m` or `-e`. | `false`       |
| `-c`       | `--compression-level` | Sets the numerical compression level for the zstd algorithm.                             | `19`          |
| `-w`       | `--window`            | Hashing algorithm window size (e.g., "2KB", "4KB"). Recommended: 2KB.                    | `2KB`         |
| `-d`       | `--dictionary`        | Compression algorithm dictionary size (e.g., "16KB", "32KB"). Recommended: 16KB.         | `16KB`        |
| `-b`       | `--hash-bit-length`   | Sets the hashing algorithm bit length. Default value is 64. If the hash verification stage fails try setting to 128. | `64`          |
|            | `--auto-tune`         | Autotune the window and dictionary sizes not given with `-w` or `-d`, starting from the defaults (in optical mode, from one size below them). Never picks sizes estimated to be worse than the defaults. Works in both modes. | `false`       |
|            | `--autotune-timeout`  | Stops tuning after a trial that took longer than this many seconds, keeping the best size found (or the default, if it hadn't been tried yet). | `15`        |
|            | `--dictionary-training`| How the dictionary is trained: `fast` (a sample sized to the dictionary), `full` (all unique data; slower, and holds a copy of it in memory) or `optimize` (zstd's optimizing trainer on the sample; the smallest archives, about eight times slower than `fast`). | `fast`        |
| `-t`       | `--threads`           | Sets max worker threads. Defaults to all available logical cores.                        | All cores     |
|            | `--ignore-config`     | Forces application to not read its config and won't create one if it doesn't already exist. | `false`       |
|            | `--low-memory`        | Keeps chunks out of memory, as happens anyway when the input doesn't fit. Chunks are read again from the input files, which must not change until compression finishes. Can be slower. | `false`       |
| `-f`       | `--force`             | Replaces output files that already exist (the archive, or extracted files) and creates the output directory if it doesn't exist. | `false`       |
| `-p`       | `--progress`          | Shows progress bars while compressing or extracting, unless `--quiet` is set.            | `false`       |
|            | `--split-bins`        | Extracts each disc as one BIN per track, named as Redump names them, instead of one BIN. Without it, GD-ROMs and discs with sessions are extracted as their original files. | `false`       |
| `-q`       | `--quiet`             | Activates quiet mode, suppressing non-essential output.                                  | `false`       |
| `-h`       | `--help`              | Prints comprehensive help information and exits.                                         | N/A           |
|            | `--disable-logging`   | Disables logging messages to log file.                                                   | `false`       |
|            | `--mode`              | Engages specialized mode. Currently only supports `optical`. Default is used when not provided. | N/A    |

---

## Helper Scripts

Bash and PowerShell scripts have been made for processing a whole library are also included in this repository. Their use is encouraged.

The guide and the scripts can be found [here](./helper_scripts/):

---

## Error Handling & Reliability

SpriteShrink is designed to be robust. It gracefully handles malformed inputs, ensures data integrity (byte-for-byte identical extraction), and provides clear, actionable error messages. Archives and extracted files are written to a temporary file in the destination folder and renamed into place only once complete, so a cancelled or failed run leaves no partial file and an existing file keeps its old contents. Without `-f`, SpriteShrink never replaces a file that is already there: compression checks the archive name first, extraction checks every file it will write before writing any of them, and the final rename refuses to replace a file that appeared in the meantime. A process that is killed outright, rather than cancelled, can leave a hidden `.<name>.<random>.tmp` file behind, which is safe to delete.

---

## License

This project utilizes multiple licenses for its different components. Please ensure you understand and comply with the license for any part of the project you use.

-   **Cli Application (`sprite_shrink`)** is licensed under the **[GNU General Public License v3.0 (GPLv3)](https://www.gnu.org/licenses/gpl-3.0.en.html)**.
This is a copyleft license, which means that any derivative works of the application must also be licensed under the GPLv3.

-   **Sprite Shrink Library (`lib_sprite_shrink`)** is licensed under the **[Mozilla Public License 2.0 (MPL-2.0)](https://www.mozilla.org/en-US/MPL/2.0/)**. This is a "weak copyleft" license. It requires that modifications to the library's source files be shared under the MPL-2.0, but it allows you to link the library into a larger work under a different license.

-   **SSMC Specification (`SPECIFICATION.md`)** is licensed under the **[Creative Commons Attribution 4.0 International (CC BY 4.0)](https://creativecommons.org/licenses/by/4.0/)**. This license allows you to share and adapt the specification for any purpose, even commercially, as long as you give appropriate credit.

-   **User Manual (`user_manual.md`)** is licensed under the **[Creative Commons Attribution 4.0 International (CC BY 4.0)](https://creativecommons.org/licenses/by/4.0/)**. This license allows you to share and adapt the specification for any purpose, even commercially, as long as you give appropriate credit.

---

## Frequently Asked Questions

Have a question? It may be answered here! Check here before asking elsewhere for (hopefully) a quick answer.

**Q: Which `--dictionary-training` level should I use?**
  
  A: The default, `fast`, trains on a sample of the data: 128 bytes per dictionary byte, at least 16 MiB, so 16 MiB at the default 16 KB dictionary. With the default dictionary it makes archives as small as `full` while training in a fraction of a second instead of tens of seconds, and its memory doesn't grow with the input. `optimize` uses zstd's slower optimizing trainer on the same sample: on a three-disc set it made the archive about 0.5% smaller and took about eight times as long as `fast`. It needs several times the sample's size in memory, which stays modest at the default dictionary size but grows with `-d`. `full` trains on all of the unique data (up to 4 GiB) and holds a copy of it in memory; it's only worth it with large dictionaries (128 KB or more), where it was about 0.1% smaller than `fast`.
  
  
**Q: Why was the compression ratio low when I archived a large collection of ROMs into one archive file?**
  
  A: SpriteShrink achieves its high compression ratios by finding and eliminating redundant data between similar files, like different versions or regional variants of the same game. When used on a large library of unrelated files, there's very little duplicate data to find between each distinct game, so the space savings will be minimal. For best results, use it on a per game basis, as detailed in the [Intended Use Cases and Limitations](#intended-use-cases-and-limitations) section.
  

**Q: Should I provide `.zip` files as input, or the uncompressed ROMs?**
  
  A: You should always provide the raw, uncompressed files (e.g., .iso, .bin, .sfc) directly to SpriteShrink. The tool's main advantage is finding redundant data inside the files themselves. If you pre-compress your ROMs into .zip or .7z archives, their content becomes scrambled from SpriteShrink's perspective, and it will not be able to find any duplicate data, leading to poor results.
  
  
**Q: How is this different from general-purpose archivers like 7-Zip, WinRAR, or `tar.zst`?**
  
  A: General purpose archivers typically compress each file individually using a finite data window. SpriteShrink, on the other hand, is a deduplicating archiver that compares data across all files in the set. It analyzes a group of similar files and stores any shared data chunks just once. This content-defined chunking approach is what allows it to achieve significantly better compression ratios on its intended content, such as multiple regional versions or updated variants of the same game.
  
**Q: What should I do if compression fails with a hash verification error?**
  
  A: A hash verification error indicates a rare "hash collision" occurred during the deduplication process. While uncommon, you can typically resolve this by increasing the hash size. Try running the command again with the --hash-bit-length 128 flag. This uses a larger hash, making collisions far less likely.
  
  
**Q: When should I use `--auto-tune`?**
  
  A: The --auto-tune flag is useful when you want the smallest archive for a set of files and are willing to wait longer. It tries window sizes, then dictionary sizes, starting from the defaults and moving the way the estimated archive gets smaller, and keeps the smallest. Each estimate counts the whole archive, including the manifests and chunk index, which grow as windows get smaller. In optical mode the discs are classified once and only cut up again for each window size. On a set of three PlayStation discs in default mode, it took about 18 seconds and made the archive about 5% smaller than the defaults. It never picks sizes estimated to be worse than the defaults.
  

---
## AI Policy

The author of this project has used AI to assist them in the coding process such as researching rust crates, verifying logic, discussing potential solutions for various problems encountered, helped refine and write documentation, etc. This project was not vibe coded. Any bad code found is the responsibility of author an not an incompetent AI that vibe coded and was blindly used. Any contributions will be verified by the author and poor quality code AI generated or not, will be denied.

---

## Support and Contact

If you encounter issues or would like to provide feedback, please open an issue on the [GitHub Issues page](https://github.com/Zade222/SpriteShrink/issues). Please understand that the issue tracker isn't a forum. It is for tracking feature requests, problems, issues, etc.

If you want to discuss the software and it's capabilities with others please use the [GitHub Discussions page](https://github.com/Zade222/SpriteShrink/discussions).

To contribute, see the [contributing guidelines](CONTRIBUTING.md), which also cover what issues and discussions are for. Everyone taking part is expected to follow the [Code of Conduct](CODE_OF_CONDUCT.md).
