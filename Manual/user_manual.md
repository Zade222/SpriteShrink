# SpriteShrink User Manual

Welcome to the official user manual for SpriteShrink! This guide provides everything you need to know to effectively use the application, from basic commands to advanced performance tuning and everything in between.

## Table of Contents

- [SpriteShrink User Manual](#spriteshrink-user-manual)
  - [Table of Contents](#table-of-contents)
  - [A Gentle Introduction to the Command Line](#a-gentle-introduction-to-the-command-line)
    - [What is a Command-Line Interface?](#what-is-a-command-line-interface)
    - [Why Use a CLI?](#why-use-a-cli)
    - [Opening Your Terminal](#opening-your-terminal)
    - [Basic Concepts](#basic-concepts)
  - [Getting Started](#getting-started)
    - [Installation](#installation)
  - [Core Concepts](#core-concepts)
    - [What Problem Does SpriteShrink Solve?](#what-problem-does-spriteshrink-solve)
    - [How It Works](#how-it-works)
  - [Usage Guide](#usage-guide)
    - [1. Compressing Files into an `.ssmc` Archive](#1-compressing-files-into-an-ssmc-archive)
    - [2. Inspecting an `.ssmc` Archive](#2-inspecting-an-ssmc-archive)
    - [3. Extracting Files from an `.ssmc` Archive](#3-extracting-files-from-an-ssmc-archive)
    - [4. Verifying an Archive](#4-verifying-an-archive)
  - [Command Line Reference](#command-line-reference)
    - [Exit Status](#exit-status)
  - [Advanced Usage \& Performance Tuning](#advanced-usage--performance-tuning)
    - [The Configuration File](#the-configuration-file)
      - [Configuration File Location](#configuration-file-location)
  - [Helper Scripts](#helper-scripts)
  - [Troubleshooting](#troubleshooting)
  - [License and Support](#license-and-support)

---

## New to the Command Line?

If you're new to command-line interface (CLI) applications, this section is for you!

### What is a Command-Line Interface?

A CLI is a text-based way to interact with your computer. Instead of clicking on icons and buttons, you type commands to tell the computer what to do. It might seem intimidating at first, but it's an incredibly powerful and efficient way to perform tasks. SpriteShrink is a CLI tool, meaning you'll run it from a terminal.

### Why Use a CLI?

*   **Power & Flexibility**: CLIs give you fine-grained control over the application's behavior through flags and options.
*   **Automation**: You can easily write scripts to perform complex, repetitive tasks—something the included [Helper Scripts](#helper-scripts) do for you!
*   **Efficiency**: Once you're comfortable, using a CLI can be much faster than navigating graphical menus.

### Opening Your Terminal

*   **Windows**: Press `Win + X`, and click Windows Terminal to open a terminal window.
*   **macOS**: Open the "Terminal" app from your Applications/Utilities folder.
*   **Linux**: Look for "Terminal" in your applications menu, or use a shortcut like `Ctrl + Alt + T`. The terminal will likely be Gnome Terminal, Konsole or whatever your distribution has provided by default. Given the open nature of Linux you may have even installed one you prefer over the default one but use whatever you like.

### Basic Concepts

*   **Command**: The name of the program you want to run (e.g., `sprite-shrink`).
*   **Argument/Flag**: Options that modify the command's behavior. They usually start with a hyphen (`-i`) or double hyphen (`--input`).
*   **Path**: A "road map" to a file or directory.
    *   **Absolute Path**: A full address from the root of your filesystem (e.g., `'C:\Users\user\Games'` or `'/home/user/games'`).
    *   **Relative Path**: A path from your current location (e.g., `../games` means "go up one level, then into the games directory").
    *   Most applications and terminal interpret spaces as different aspects/flags of a command, be sure to use single quotes to enclose paths such as `'/home/user/fun games'`. If you were to use a path without the single quotes for a path with a space it will cause an error.

Your first step with any CLI tool should be to ask for help. This is usually done with `-h` or `--help`. Navigate to the directory where you extracted SpriteShrink and try it:

```bash
# On Windows
.\sprite-shrink.exe --help

# On Linux/macOS
./sprite-shrink --help
```

This command will print a full list of all available arguments and what they do. While SpriteShrink has help text that is called in this manner, you can call the help text of most other cli applications in this way too!

Also note the `.\` or `./` before the sprite-shrink command. This tells your system to run or execute an application in the current working directory where your terminal is looking. Some operating systems and linux distros provide an easy way to open a terminal in a file browser by right clicking an empty space of a folder and clicking something along the lines of `Open Terminal Here` or `Open Power Shell Here`. Otherwise you will need to set the working directory to where the executable is stored using `cd`.

Using `cd` is straight forward. To get a list of files and folders in the current working directory use the `ls` command on linux or macos or `dir` on windows. Then type the name of the folder or subdirectory you want to move to such as `cd Games` or `cd 'RPG Games'`(Note the use of the single quotes as explained from earlier).

---

## Getting Started

### Installation

You have two primary ways to get SpriteShrink:

1.  **Pre-compiled Binaries (Recommended)**: The easiest way is to download the latest version for your operating system from the [GitHub Releases page](https://github.com/Zade222/SpriteShrink/releases). Simply download, unzip, and you're ready to go.

2.  **Building from Source**: If you are a developer, someone who prefers to compile things themselves or a binary isn't available for your system, you can build it yourself. This requires the [Rust toolchain](https://www.rust-lang.org/tools/install). For detailed instructions, please refer to the [Building from Source section in the README.md file](../README.md#building-from-source-for-developers).

---

## Core Concepts

### What Problem Does SpriteShrink Solve?

Standard archiving tools compress files individually. SpriteShrink analyzes game files differently. For a single game, you might have the USA version, a European version, a Japanese version, and maybe a "Rev A" or "Rev B" bug-fix release. All these files are very similar, containing large amounts of identical data such as game assets, code and music.

Standard compression tools like ZIP or 7-Zip compress each file individually using what is known as solid compression. They can't see that the same data exists in multiple files, so they store it over and over again depending on the parameters given to the compression application.

SpriteShrink is different. It's **content-aware**. It looks inside all the files and finds the identical pieces. By storing each unique piece of data only *once*, it achieves much higher compression ratios for these kinds of collections.

### How It Works

SpriteShrink uses a multi-stage process to intelligently archive your files:

1.  **Chunking**: It breaks your files into small, variable-sized chunks using an algorithm that ensures identical data segments result in identical chunks.
2.  **Deduplication**: It keeps only one copy of each unique chunk, discarding all duplicates.
3.  **Compression**: It then compresses this set of unique chunks using the highly efficient Zstandard algorithm.
4.  **Archiving**: Finally, it packs the compressed data and a manifest (a list of the original files and how to rebuild them) into a single `.ssmc` file.

This combination of deduplication and compression results in superior storage savings for file sets with redundant data.

---

## Usage Guide

SpriteShrink operates in three main modes: **compressing**, **inspecting**, and **extracting**.

### 1. Compressing Files into an `.ssmc` Archive

This is the primary function of SpriteShrink. You point it at a directory of files, and it creates a single, highly optimized `.ssmc` archive.

**Command Structure:**
`./sprite_shrink -i <path_to_your_files> -o <path_for_your_archive.ssmc>`

*   `-i` or `--input`: The path to the directory containing the files you want to compress.
*   `-o` or `--output`: The desired path and filename for the new `.ssmc` archive. If the name doesn't already end in `.ssmc` (in any case), `.ssmc` is added: `-o roms` writes `roms.ssmc`, and `-o roms.v2` writes `roms.v2.ssmc`. If that file already exists, SpriteShrink stops without changing it unless you add `-f`.

**Example:**
Let's say you have your game variants in a folder named `MyGameCollection`.

```bash
./sprite_shrink -i ./MyGameCollection -o ./MyGame.ssmc -p
```

*   This command reads all files inside `MyGame`.
*   It creates a new archive named `MyGame.ssmc` in the current directory.
*   The `-p` flag shows a progress bar for each step so you can see what's happening.
*   When it's done, it prints the archive's size and the input's size, with the archive as a percentage of the input.

Each file is stored under its file name, so every input must have a different name. If you give several folders with `-i` and two of them hold a file with the same name, such as `USA/game.rom` and `Europe/game.rom`, SpriteShrink lists the clashing names and stops before writing anything. Rename one of the files and run it again.

A name must also work as a file name on Windows, macOS and Linux, because the archive can be extracted on any of them. A name containing `:`, `\` or a control character, ending in a dot or space, or using a Windows device name such as `CON` or `LPT1` (with or without an extension, so `nul.bin` too), is refused before anything is compressed.

### 2. Compressing Optical Disc Images (Optical Mode)

   SpriteShrink features a specialized "Optical Mode" designed specifically for CD-based disc images (like PlayStation 1, Sega Saturn, or Sega CD games). Unlike standard file compression, this mode understands the structure of the disc (sectors, audio tracks, error correction), allowing for safe, bit-perfect restoration and superior compression of game data and CD audio.

   **Supported Formats:**
   *   **.cue/.bin**: The standard for raw disc images.
   *   **.m3u/.m3u8**: Playlists used to group multi-disc games into a single "collection" within the archive.

   Extensions are matched in any letter case, so `GAME.CUE` and `SET.M3U` are found too.

   **Command Structure:**
   `./sprite_shrink --mode optical -i <path_to_images> -o <output_filename>`

   *   `--mode optical`: Activates the specialized disc processing engine.
   *   `-i`: Directory containing your `.cue` and `.m3u` files.
   *   `-o`: The output filename. Note that Optical Mode creates **`.ssmd`** (SpriteShrink Media Disc) archives instead of `.ssmc`, and adds `.ssmd` to the name unless it already ends in it.

   **Example:**
   Compressing a folder of PlayStation games:
  ./sprite_shrink --mode optical -i ./PS1_Game -o ./MyPS1Game.ssmd


   **Key Features of Optical Mode:**
   *   **Audio Compression**: Redundant CD-DA (audio) tracks are analyzed and compressed/deduplicated separately from data tracks.
   *   **Multi-Disc Collections**: If you include an `.m3u` file containing filenames of `.cue` sheets (e.g., "Final Fantasy VII (Disc 1).cue", etc.), SpriteShrink will link them together into a group. Lines starting with `#` are comments. When you list the archive, discs in a group share a number in the `Grp` column (`group` with `-m`); discs in no group show `-` (`null`). Each line is matched to a disc by its `.cue` file name, in any letter case, so `DISC 1.CUE` groups `Disc 1.cue`. A playlist saved in an encoding other than UTF-8, such as Shift-JIS, is read like a CUE sheet: lines with non-ASCII names have to be UTF-8 to match their disc. A playlist that can't be read stops the run with an error naming it. An archive holds at most 255 groups; a 256th playlist that lists discs stops the run with an error naming that playlist.
   *   **Unique Disc Names**: Each disc is stored under its `.cue` file's name, so every `.cue` sheet must have a different name, even when they are in different folders. Each disc's `.bin` files are read from the folder its `.cue` file is in.
   *   **Integrity Verification**: Each disc's XXH3-64 hash is stored in the archive. Before the archive is written, every disc is rebuilt from its deduplicated chunks and checked against it, so a disc that would not rebuild bit-perfect stops the run. Extraction checks the same hash.
   *   **CUE Sheet Contents**: The archive keeps each track's type, its `INDEX` positions and any `PREGAP` or `POSTGAP`, which together set where every track sits on the disc. Other commands, such as `FLAGS`, `CATALOG`, `ISRC`, CD-Text and most `REM` lines, don't change the disc's layout and aren't stored; SpriteShrink prints a warning naming the ones it drops. A `FILE`, `TRACK`, `INDEX`, `PREGAP` or `POSTGAP` line it can't read, such as a `FILE` name without quotes or a number in full-width digits, stops the compression with an error naming the line, since dropping it would put the disc's tracks in the wrong places.
   *   **Text Encoding**: Sheets saved in an encoding other than UTF-8, such as Shift-JIS, are read. Text in lines that aren't stored, like `TITLE`, doesn't matter. A `FILE` name with non-ASCII characters has to be UTF-8, or its `.bin` isn't found and SpriteShrink reports the path it looked for.
   *   **Dreamcast (GD-ROM) Discs**: Sheets in Redump's Dreamcast format, with `REM SINGLE-DENSITY AREA` and `REM HIGH-DENSITY AREA` lines, are supported. A GD-ROM is never joined into one `.bin`: it is extracted as its original `.bin` files with a CUE sheet in the same layout, or with `--split-bins`, as one file per track named as Redump names them. For a disc compressed from Redump's files, both give the same files as the originals, with the same checksums. They haven't been tried in an emulator. Since a GD-ROM can be extracted as its original files, one whose `FILE` names can't be written back (a name with a folder in it, or two names that differ only in letter case) is refused when compressing.
   *   **Multi-Session Discs**: Sheets with `REM SESSION` lines, such as Enhanced CDs with audio in the first session and data in the second, are supported, both in Redump's layout (a file per track) and as IsoBuster and ImgBurn write them (one file). The `REM LEAD-IN`, `REM PREGAP` and `REM LEAD-OUT` lines between sessions are kept. These lines mean different things in the two layouts, so a disc with sessions is never joined into one `.bin`: it is extracted in its original layout, and, like a GD-ROM, is refused when compressing if its `FILE` names can't be written back. With `--split-bins`, a disc already in a file per track is extracted per track as usual, but one whose sessions share a file is extracted as that file, with a warning: its sheet doesn't say whether the gap between sessions is in the file, so it can't be cut per track safely.
   *   **Extracted Files**: A CD is extracted as one `.bin` file named after the disc, with a CUE sheet listing it, even if it was compressed from several files. With `--split-bins`, it is extracted as one `.bin` per track, whatever files it was compressed from, named as Redump names them: `<disc> (Track 1).bin`, with two digits (`(Track 01)`) when the disc has 10 or more tracks, and just `<disc>.bin` for a one-track disc. Each track's pregap, when it's in the data (`INDEX 00`), is at the start of that track's file, and the CUE sheet's `INDEX` times count from the start of each file. A disc compressed from Redump's files comes back as the same files. Two discs whose extracted files share a name, such as two GD-ROMs' original `track01.bin`, can't be extracted into the same folder; extract each into its own. CUE sheets are written with Windows (CRLF) line endings, as CDRWIN, which the format comes from, and Redump write them.

### 3. Inspecting an `.ssmc` or `.ssmd` Archive

Before you extract files, you need to know what's inside the archive. The file list mode lets you view the contents.

**Command Structure:**
`./sprite_shrink -i <path_to_your_archive.ssmc> -l`

*   `-i` or `--input`: The path to the `.ssmc` archive you want to inspect.
*   `-l` or `--list`: This flag activates file list mode and lists all the files in an archive.

**Example:**

```bash
./sprite_shrink -i ./MyGame.ssmc -l
```

**Output:**
The tool will print a table listing all the files in the archive, each with an **index number**. This index is crucial for extraction.

```
Index   | Filesize      | Filename
----------------------------------
1       | 4.2 MB        | MyGame (Europe).rom
2       | 4.2 MB        | MyGame (Japan).rom
3       | 4.2 MB        | MyGame (USA).rom
```

Files are listed in name order. For a `.ssmd` archive the table also has a `Grp` column showing each disc's collection.

For automation, you can get this same information in a machine-readable format using the `-m` (`--metadata`) flag.

### 3. Extracting Files from an `.ssmc` Archive

Once you know the index of the file(s) you want, you can extract them.

**Command Structure:**
`./sprite_shrink -i <archive.ssmc> -o <output_directory> -e <indices>`

*   `-i` or `--input`: The `.ssmc` archive to extract from.
*   `-o` or `--output`: The directory where the extracted files should be saved.
*   `-e` or `--extract`: The index or indices of the files to extract. You can specify multiple indices separated by commas (e.g., `1,2`) or a range (e.g., `1-3`).

**Example:**
Let's extract the Japan and USA versions (indices 2 and 3) from our `MyGame.ssmc` archive into a folder called `ExtractedGames`.

```bash
./sprite_shrink -i ./MyGame.ssmc -o ./ExtractedGames -e 2,3 -f
```

*   This will re-create `MyGame (USA).rom` and `MyGame (Japan).rom` inside the `ExtractedGames` folder.
*   The `-f` (`--force`) flag is used here to create the output directory if it doesn't already exist, and to replace either file if it's already there. Without `-f`, SpriteShrink checks every file it would write before writing any of them, and stops, listing them, if any already exists.
*   Before writing anything, SpriteShrink checks that the output folder's drive has room for everything it will extract, and checks again before each file, since other programs can use space during a long run. With `-f`, the files it replaces count as free space, since each is removed when its new copy is finished. If there isn't enough, it stops and says how much is needed and how much is free. If the drive doesn't report its free space, the check is skipped.
*   Each file, and each archive SpriteShrink makes, is written under a hidden temporary name in the same folder (such as `.MyGame (USA).rom.a1B2c3.tmp`) and renamed when it's complete. If SpriteShrink is stopped abruptly (killed, or the power goes out), that file can stay behind. The next run that writes the same file warns about it with its size, and you can delete it. SpriteShrink never deletes it itself. Where the file system supports file locks, it doesn't list one that another SpriteShrink run is still writing; where it can't tell, the warning says so.
*   For `.ssmd` archives, if the disc image was split across multiple bin files or if it was just one bin file, extraction will reconstruct it as a single bin file and   the cue file will reflect that.

### 4. Verifying an Archive

To check that an archive is undamaged, for example after copying it to another drive, verify it.

**Command Structure:**
`./sprite_shrink -i <archive> --verify` (or `-v`)

SpriteShrink decodes every file or disc in the archive and checks it against the hashes stored in the archive, as extraction does, but writes nothing. Each file in an `.ssmc` archive is checked chunk by chunk. Each disc in an `.ssmd` archive is rebuilt and checked chunk by chunk, audio block by audio block, and as a whole disc. It takes about as long as extracting the whole archive.

```bash
./sprite_shrink -i ./MyGame.ssmc --verify
```

If every check passes it prints the number of entries and bytes checked, unless `-q` is set, and exits with status `0`. Otherwise it names the first file or disc that failed and exits with status `1` (see [Exit Status](#exit-status)), so scripts can check many archives one at a time. `--verify` takes one archive and can't be combined with `-o`, `-l`, `-m` or `-e`.

---

## Command Line Reference

This is a quick reference for the most common arguments. For a full list, run `./sprite_shrink --help`.

| Short Flag | Long Flag             | Description                                                              |
| :---       | :---                  | :---                                                                     |
| `-i`       | `--input`             | **Required.** Path to the input file(s) or directory.                    |
| `-o`       | `--output`            | Path to the compression/extraction output path.                          |
| `-l`       | `--list`              | View archive contents in a plain text table.                             |
| `-e`       | `--extract`           | Extract files by index (e.g., `1,3,5-7`).                                |
| `-v`       | `--verify`            | Check every entry in an archive against its stored hashes, writing nothing. |
| `-p`       | `--progress`          | Show progress bars while compressing or extracting (not with `-q`).      |
| `-f`       | `--force`             | Replace output files that already exist, and create the output directory if it doesn't exist. |
|            | `--split-bins`        | Extract each disc as one `.bin` per track, named as Redump names them, instead of one `.bin`. Without it, GD-ROMs and discs with sessions are extracted as their original files. |
| `-q`       | `--quiet`             | Suppress all non-error output.                                           |
| `-h`       | `--help`              | Print the full help message and exit.                                    |
|            | `--mode`              | Specify a specialized mode other than the default such as `optical`      |

### Exit Status

SpriteShrink's exit status tells scripts whether a run worked:

| Status | Meaning |
| :--- | :--- |
| `0` | The run finished successfully. |
| `1` | The run failed, for example because of an invalid argument, a missing file or a damaged archive. The error is printed to the terminal. |
| `130` | The run was cancelled with `Ctrl+C`. |

The [Helper Scripts](#helper-scripts) use this to report which games failed.

Warnings, errors and the `--progress` bars are printed to standard error. Everything else, including the `--list` and `--metadata` output, goes to standard output, so a script can read the JSON from standard output even when a warning is shown.

---

## Advanced Usage & Performance Tuning

SpriteShrink offers several options to fine-tune the compression process. For most users, the defaults are enough. However, if you want to squeeze out every last byte of space or are working on a resource-constrained system, these flags are for you.

*   `-c <1-22>` or `--compression-level <1-22>`: Sets the Zstandard compression level. Higher levels are slower but produce smaller files. The default (`19`) is a strong setting. A good alternative is `3` for a respectable compressed size, albeit at a much faster compression speed.

*   `--auto-tune`: Tries different window sizes, then dictionary sizes, and keeps the ones that give the smallest archive for your data, in both default and optical mode. A size you give with `-w` or `-d` is used as it is and not tuned. Tuning starts at the default size (in optical mode, at the size below it, 4 KB for the window and 64 KB for the dictionary) and keeps doubling while the estimated archive gets smaller; in default mode, if the size above the default is no better, it halves instead. Each estimate counts the whole archive, so it never picks sizes estimated to be worse than the defaults. It takes several times as long as compressing once. Use it when file size is your priority.

*   `--dictionary-training <fast|full|optimize>`: Chooses how the compression dictionary is trained. `fast` (the default) trains on a sample of your data spread across all of it, 128 bytes per dictionary byte and at least 16 MiB; it's quick and its memory doesn't grow with the input. `optimize` runs Zstandard's slower optimizing trainer on the same sample for the smallest archives (about 0.5% smaller on a three-disc set, about eight times slower than `fast`); it needs several times the sample's size in memory, which grows with `-d`. `full` trains on all of the unique data, up to 4 GiB, and holds a copy of it in memory; it only helps with large dictionaries (128 KB or more), by about 0.1%. Auto-tune's trials always train on the `fast` sample, whatever level you choose, since they only compare sizes; the archive itself is trained with your level.

*   `--low-memory`: If you are running SpriteShrink on a machine with limited RAM (e.g., a Raspberry Pi), this flag keeps chunks out of memory. SpriteShrink then keeps only where each chunk was found and reads it again from the input files (in optical mode, the BIN files) when it's needed, so the input files must stay in place and unchanged until compression finishes; a file that changes stops the run with an error naming it. SpriteShrink does this by itself when the input won't fit in memory. It can be slower, but keeps the system from running out of memory.

*   `-t` or `--threads`: By default, SpriteShrink uses every thread your CPU offers. You can use this flag to limit the number of threads if you need to use your computer for other tasks while it's running (e.g., `-t 4`).
    Extra threads from SMT (Hyper-Threading on Intel) don't always help SpriteShrink. On one test machine with 12 cores and 24 threads, three discs without audio tracks (Final Fantasy VII) decoded fastest with 12 threads, about 12% faster than with 24, while three discs with audio tracks (Wipeout) were fastest with all 24 and 26% slower with 12. Keep this in mind when choosing a thread count. To find your core count, run `lscpu` on Linux ("Core(s) per socket" times "Socket(s)"), look under Task Manager → Performance → CPU on Windows ("Cores" against "Logical processors"), or run `sysctl hw.physicalcpu` on macOS. To compare thread counts on your own archives, time `sprite-shrink -i game.ssmd --verify -t N` for a few values of N: `--verify` decodes everything without writing any files.

* `-w <size>` or `--window <size>`: This flag allows you to manually set the window size for the content-defined chunking algorithm (e.g., 2kb, 4kb). The window size is the average size of the data chunks; chunks range from a quarter of it to four times it. Smaller chunks can lead to better deduplication on files with small, repetitive segments. This is automatically handled by --auto-tune, but manual control is available for fine-tuning. The default is 2 KB in default mode and 8 KB in optical mode. The window must be between 256 bytes and 4 MiB; SpriteShrink rejects any other size before it starts compressing.
  In optical mode, a large window slows down a program that reads sectors straight from the archive, such as an emulator using the SpriteShrink library, whenever it jumps to another part of the disc: each jump decodes the whole chunk holding the sector. With a 1 MiB window, a jump took about 0.8 ms, against about 6 µs at the default; reading in order stays fast. For Final Fantasy VII, a 1 MiB window also made the archive only 0.3% smaller and took 75% longer to compress. The window only applies when compressing, so `-w` (or `window_size` in the configuration file) is ignored when you list or extract.

* `-d <size>` or `--dictionary <size>`: Manually sets the size of the compression dictionary (e.g., 16kb, 32kb). The dictionary is a small file, generated from samples of your input data, this helps the Zstandard compression algorithm used by SpriteShrink to achieve much better compression ratios. A larger dictionary can significantly improve compression for datasets with a lot of repetitive patterns, but it will increase memory usage and the initial training time. The recommended default is 16kb. Zstandard can't train a dictionary under 256 bytes: `-d 0` builds the archive without one, and a size from 1 to 255 bytes does the same with a warning, since it's likely a missing unit (`-d 100` instead of `-d 100kb`).

* `-b <64|128>` or `--hash-bit-length <64|128>`: By default, SpriteShrink uses a 64-bit hash to identify unique data chunks. While the chance of two different chunks producing the same hash (a "collision") is astronomically low, it is not zero. This flag allows you to increase the hash size to 128 bits. This makes collisions even less likely, at the cost of a minor increase in memory usage, CPU time and final archive size. It is recommended to use this option if the hash verification step fails.

* `--autotune-timeout <seconds>`: When using --auto-tune, sets a time limit, in seconds, for each trial (the default is 15). Once a trial takes longer, tuning stops and uses the best size found so far, or the default size if tuning hadn't reached it yet. In optical mode, the first window size trial doesn't count reading the discs.

* `--ignore-config`: SpriteShrink can load settings from a configuration file for convenience. This flag forces the application to ignore that file and run with its default settings or the ones you provide on the command line. This is useful for scripting or when you want to ensure a clean, predictable run without any stored preferences interfering.

* `--disable-logging`: By default, SpriteShrink creates a SpriteShrink.log file to help with debugging. If you do not need this log file, you can use this flag to prevent it from being created. This is useful for keeping your working directory clean or when running the tool in environments where file writes are restricted.

### The Configuration File

For users who frequently use the same settings, SpriteShrink supports a configuration file to set your own defaults. This allows you to avoid typing the same flags (like `--compression-level` or `--threads`) every time you run the application.

When you run SpriteShrink, it looks for a configuration file and applies its settings automatically. Any flags you provide on the command line will always override the settings in the configuration file for that specific run.

The application will also automatically create a default configuration file for you the first time it is run.

#### Configuration File Location

The configuration file is named SpriteShrink-config.toml and is stored in a standard location depending on your operating system:

* **Windows**: `C:\Users\<YourUser>\AppData\Roaming\SpriteShrink\config\SpriteShrink-config.toml`
* **macOS**: `/Users/<YourUser>/.config/spriteshrink/SpriteShrink-config.toml`
* **Linux**: `/home/<YourUser>/.config/spriteshrink/SpriteShrink-config.toml`

On macOS and Linux, if `XDG_CONFIG_HOME` is set, the folder is `$XDG_CONFIG_HOME/spriteshrink` instead.

If SpriteShrink can't find your home directory (for example in a container run as a user with no home), it can't find the configuration file, even one under `XDG_CONFIG_HOME`. If there's no configuration file and the folder for one can't be created or written to, it can't write the default one either. In both cases it uses the default settings, as `--ignore-config` does, and warns about it; `--ignore-config` turns that warning off.

The configuration file uses the TOML format, which is designed to be easy to read and edit. Below is an example file showing all the available options with comments explaining what they do. You can edit this file to change SpriteShrink's default behavior.

A setting the file leaves out takes its default. A key that isn't a setting, such as a misspelt name or one from an older version, is ignored, and SpriteShrink warns about it at the start of each run (with `--quiet`, it doesn't). If a setting has a value of the wrong type, such as `compression_level = "high"`, SpriteShrink stops before doing anything and shows the line, with a mark under the value and the reason.


```toml
# Sets the numerical compression level.
# Default = 19
compression_level = 19

# Sets the hashing algorithm window size (e.g., "2KB", "4KB").
# Default = "2kb"
window_size = "2kb"

# Sets the zstd compression algorithm dictionary size.
# Default = "16kb"
dictionary_size = "16kb"

# Sets the hashing algorithm bit length.
# Default = 64
hash_bit_length = 64

# Enable (true) or disable (false) whether to auto tune the window and/or
# dictionary size.
# Default = false
auto_tune = false

# Sets the maximum time for each auto tune trial to take. If exceeded, tuning
# stops with the best size so far (or the default, if not yet tried).
# Default = 15 seconds
autotune_timeout = 15

# How the zstd compression dictionary is trained:
# "fast": on a sample of the data sized to the dictionary (128 bytes of
#   sample per dictionary byte, at least 16 MiB). Quick, and uses little
#   memory.
# "full": on all of the data, up to 4 GiB. Slower, and holds a copy of it
#   in memory; with dictionaries of 128 KiB or more it can be about 0.1%
#   smaller.
# "optimize": zstd's optimizing trainer on the same sample as "fast". The
#   smallest archives, about eight times slower than "fast".
# Default = "fast"
dictionary_training = "fast"

# Sets the maximum number of worker threads to use.
# 0 means use all available cores.
threads = 0

# The priority to compress, extract and verify at. Other programs get the CPU
# first when it's busy. SpriteShrink never raises its own priority.
# - "normal" keeps the priority SpriteShrink was started with
# - "low" is nice 7 on Linux and "below normal" on Windows
# - "lowest" is nice 19 on Linux and "idle" on Windows (Task Manager's "Low")
# - a number from 0 to 19 is a nice value, on Linux only
# It has no effect on macOS yet.
# Default = "low"
priority = "low"

# Enable (true) or disable (false) low memory mode. Keeps chunks out of
# memory even if the application determines there is enough memory: they
# are read again from the input files, which must not change until
# compression finishes.
# Default = false
low_memory = false

# Enable (true) or disable (false) printing the --list output in json
# format, as the --metadata flag does.
# Default = false
json_output = false

# Whether to print anything to console. True will disable printing to console
# and false will enable.
# Default = false
quiet_output = false

# Specifies the amount of days the application will retain log files. Any log
# file found to be older than the retention period, upon the application being
# run, will be removed. A value of 0 will keep logs forever.
# Default = 7
log_retention_days = 7

# Sets the log file verbosity level when enabled.
# - error will only log errors.
# - warning includes warning messages and the above messages (errors)
# - info includes info messages and the above messages (errors and warnings)
# - debug includes debug messages and the above messages
#   (errors, warnings and info)
# - off disables the creation of a log file and won't write any messages to one
#   if one exists
# Default = "error"
log_level = "error"
```

---

## Helper Scripts

For processing an entire library of games, using the command line for each one can be tedious. To solve this, we provide helper scripts that can automate the process of finding and compressing game sets.

These scripts are located in the [`helper_scripts`](../helper_scripts/) directory. Please read the `README.md` file in that directory for detailed instructions on how to use them.

---

## Troubleshooting

*   **"File not found" or "The system cannot find the path specified"**: Double-check your `-i` and `-o` paths. Make sure there are no typos. Remember to use `./` for files in the current directory.

*   **"File already exists" or "These files are already in the output folder"**: SpriteShrink doesn't replace a file without being told to. Choose another `-o`, move or delete the files it lists, or add `-f` to replace them. When compressing, the name checked is the archive's full name, with `.ssmc` or `.ssmd` added.

*   **"Files with duplicate file names aren't allowed"**: Two inputs would be stored under the same name, and one would be lost. Names that differ only in case, such as `game.bin` and `GAME.bin`, count as the same, because Windows and macOS would extract them to one file. Rename one of the files.

*   **"The archive would write two files to one name"**: The archive lists two entries that would be extracted to the same file name, or names that differ only in case. SpriteShrink doesn't create such archives, so the archive is damaged or came from another program. `-f` doesn't override this; extract the other entries by number with `-e`.

*   **"Permission Denied"**: Ensure you have the rights to read the input directory and write to the output directory. On Linux/macOS, you may need to use `chmod` to adjust permissions.

*   **"Archive format 1.0 is not supported"** or **"Archive format 2.0 is not supported"**: The archive was made by an older SpriteShrink release, which wrote a format this version can't read: format 1.x, or format 2.0, which only the 2.0.0-alpha1 release wrote. The message lists the formats this version does read. Extract the archive with the release that made it, then compress the files again.

*   **When listing or extracting, errors that say "may be damaged", "past the end", "past the disc's", or "more than the ... can hold"**: The archive records a size that doesn't match its contents, usually because the file was cut short (an interrupted download or copy) or damaged on disk. SpriteShrink stops rather than reading or decoding past what the archive should hold. Copy or download the archive again. If only some files fail, extract the others by number with `-e`.

*   **Hash Verification Fails**: During compression, SpriteShrink verifies that its internal representation of the data is correct. If this fails, it may be due to a rare hash collision. You can try the compression again with `--hash-bit-length 128` to use a more robust (but slightly slower) hashing algorithm.

*   **Log Files**: SpriteShrink creates a detailed log file that can be very helpful for debugging persistent issues. If you encounter a crash or unexpected behavior, the contents of this log file provide valuable information. The log level can be configured in the [configuration file](#the-configuration-file) to provide more or less detail.

The log files are stored in a standard location for your operating system, inside a logs sub-directory:

* **Windows**: `C:\Users\<YourUser>\AppData\Local\spriteshrink\logs\`
* **macOS**: `/Users/<YourUser>/Library/Application Support/spriteshrink/logs/`
* **Linux**: `/home/<YourUser>/.local/share/spriteshrink/logs/`

The log files are rotated daily, with the base name being `debug.log.YYYY-MM-DD`. If you do not need this feature, you can turn it off completely by using the `--disable-logging` flag. If SpriteShrink can't find or can't write to the log folder (for example when there's no home directory, or it can't be written to), it writes no log file and warns about it; `--disable-logging` turns that warning off.

You can also control the verbosity of the log files by changing the log_level setting in the configuration file. Choosing the right level can help you get the exact information you need without overwhelming you with unnecessary details. The levels are hierarchical; each level includes all the messages from the levels above it.

Here is a guide to the available log levels and when to use them:

* `error` (Default): This is the default and most quiet setting. It will only record critical errors that prevent the application from performing a task, such as a corrupted archive or an invalid file path. You should use this for normal day-to-day operation.

* `warn`: This level includes all error messages, plus warnings. Warnings highlight potential issues that don't stop the application but might lead to  unexpected results, such as using a fallback setting because a value in the config was invalid.

* `info`: This level includes all error and warn messages, plus high-level informational messages about the application's progress. It will log major     events, like which mode (Compress, Extract, Info) is running and when it completes successfully. This is a good level to use if you want a general     overview of what the application is doing.

* `debug`: This is a highly verbose level that includes all of the above, plus detailed diagnostic information. It records granular operations, such as which specific file is being processed, the arguments being used, and other internal state data. This level is most useful for developers or when you are trying to pinpoint the exact cause of a complex bug.

* `off`: This setting completely disables file logging. The application will not create or write to any log files. This is equivalent to using the `--disable-logging` flag.

---

## License and Support

*   **License**: The SpriteShrink application is licensed under GPLv3, while the core library is under MPL-2.0. For specifics, please see the [License section in the README](../README.md#license).
*   **Support**: For bug reports and feature requests, please open an issue on our [GitHub Issues page](https://github.com/Zade222/SpriteShrink/issues). For general questions and discussion, please use the [GitHub Discussions page](https://github.com/Zade222/SpriteShrink/discussions).
