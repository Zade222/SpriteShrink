//! Runs the `sprite-shrink` binary end to end on inputs the baseline
//! archives don't cover.

use std::{
    fs,
    path::{Path, PathBuf},
};

use sprite_shrink::{HASH_TYPE_XXH3_128, parse_file_header};
use sprite_shrink_test_support::{
    assert_bytes_eq, rom_set, stand_in_for, tiled_bytes, with_name,
};
use tempfile::TempDir;

use crate::common::{cli_command, cli_output, reported_error, run_cli};

/// Part of the note the CLI prints when it builds an archive without a
/// compression dictionary.
const NO_DICTIONARY_NOTE: &str =
    "too little distinct data to train a compression dictionary";

/// Runs the CLI, fails the test if it reports an error, and returns what it
/// printed to stdout.
fn stdout_of(args: &[&str]) -> String {
    let output = cli_output(args);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        !reported_error(&output),
        "sprite-shrink {args:?} failed\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

/// Extracts file 1 of `archive` into `out_dir`.
/// `sheet` with CRLF line endings, as extracted CUE sheets have them.
fn crlf(sheet: &str) -> String {
    sheet.replace('\n', "\r\n")
}

fn extract_first(archive: &Path, out_dir: &Path) {
    fs::create_dir_all(out_dir).unwrap();
    run_cli(&[
        "-i",
        archive.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "-e",
        "1",
    ]);
}

#[test]
fn blank_data_disc_is_archived_without_a_dictionary() {
    let tmp = TempDir::new().unwrap();
    let input_dir = tmp.path().join("input");
    let out_dir = tmp.path().join("extract");
    let archive = tmp.path().join("blank.ssmd");
    fs::create_dir_all(&input_dir).unwrap();

    // Every sector is zero, so the data track dedups to almost nothing.
    let image = vec![0_u8; 300 * 2352];
    fs::write(input_dir.join("disc.bin"), &image).unwrap();
    fs::write(
        input_dir.join("disc.cue"),
        "FILE \"disc.bin\" BINARY\n\
         \x20 TRACK 01 MODE2/2352\n\
         \x20   INDEX 01 00:00:00\n",
    )
    .unwrap();

    let stdout = stdout_of(&[
        "--mode",
        "optical",
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    assert!(stdout.contains(NO_DICTIONARY_NOTE), "stdout:\n{stdout}");

    extract_first(&archive, &out_dir);
    let extracted = fs::read(out_dir.join("disc.bin")).unwrap();
    assert_bytes_eq(&extracted, &image, "disc.bin");
}

#[test]
fn rom_set_is_archived_with_a_dictionary() {
    let tmp = TempDir::new().unwrap();
    let input_dir = tmp.path().join("input");
    let archive = tmp.path().join("roms.ssmc");
    fs::create_dir_all(&input_dir).unwrap();
    for (name, data) in rom_set() {
        fs::write(input_dir.join(name), data).unwrap();
    }

    let stdout = stdout_of(&[
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    assert!(!stdout.contains(NO_DICTIONARY_NOTE), "stdout:\n{stdout}");
}

/// Compresses the shared ROM set from a folder in `dir`, and returns the
/// archive and the files in the order the archive lists them, by name.
fn archived_rom_set(dir: &Path) -> (PathBuf, Vec<(String, Vec<u8>)>) {
    let input_dir = dir.join("input");
    let archive = dir.join("roms.ssmc");
    fs::create_dir_all(&input_dir).unwrap();
    let mut files = rom_set();
    for (name, data) in &files {
        fs::write(input_dir.join(name), data).unwrap();
    }
    run_cli(&[
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    (archive, files)
}

#[test]
fn the_list_shows_each_file_with_its_size() {
    let tmp = TempDir::new().unwrap();
    let (archive, files) = archived_rom_set(tmp.path());

    let stdout = stdout_of(&["-i", archive.to_str().unwrap(), "-l"]);
    let rows: Vec<&str> = stdout.lines().skip(2).collect();
    let expected: Vec<String> = files
        .iter()
        .enumerate()
        .map(|(index, (name, data))| {
            #[expect(
                clippy::cast_precision_loss,
                reason = "the CLI formats sizes from an f64 the same way"
            )]
            let size = human_bytes::human_bytes(data.len() as f64);
            format!("{}\t| {size}\t| {name}", index + 1)
        })
        .collect();
    assert_eq!(rows, expected, "stdout:\n{stdout}");
}

#[test]
fn metadata_lists_each_file_as_json() {
    let tmp = TempDir::new().unwrap();
    let (archive, files) = archived_rom_set(tmp.path());

    let stdout = stdout_of(&["-i", archive.to_str().unwrap(), "-m"]);
    let listed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let expected: Vec<serde_json::Value> = files
        .iter()
        .enumerate()
        .map(|(index, (name, data))| {
            serde_json::json!({
                "index": index + 1,
                "filename": name,
                "size(bytes)": data.len(),
            })
        })
        .collect();
    assert_eq!(listed, serde_json::Value::from(expected));
}

#[test]
fn metadata_lists_each_disc_as_json() {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("discs.ssmd");
    let one = write_blank_disc(&tmp.path().join("first"), "one", 300);
    let two = write_blank_disc(&tmp.path().join("second"), "two", 320);
    // A CUE sheet is found whatever the case of its extension.
    fs::rename(
        tmp.path().join("second/two.cue"),
        tmp.path().join("second/two.CUE"),
    )
    .unwrap();
    run_cli(&[
        "--mode",
        "optical",
        "-i",
        tmp.path().join("first").to_str().unwrap(),
        "-i",
        tmp.path().join("second").to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);

    let stdout = stdout_of(&["-i", archive.to_str().unwrap(), "-m"]);
    let listed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        listed,
        serde_json::json!([
            {
                "index": 1,
                "filename": "one.bin",
                "group": null,
                "size(bytes)": one.len(),
            },
            {
                "index": 2,
                "filename": "two.bin",
                "group": null,
                "size(bytes)": two.len(),
            },
        ])
    );
}

#[test]
fn discs_in_a_playlist_share_a_group() {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("discs.ssmd");
    let dirs = ["first", "second", "third"].map(|name| tmp.path().join(name));
    write_blank_disc(&dirs[0], "one", 300);
    write_blank_disc(&dirs[1], "two", 310);
    write_blank_disc(&dirs[2], "three", 320);

    // Entries are matched to discs by file stem, so the commented-out path
    // would put disc two in the first group if comments were read.
    fs::write(
        dirs[0].join("set.m3u"),
        "#EXTM3U\n\n# second/two.cue\none.cue\n",
    )
    .unwrap();
    // A playlist is found whatever the case of its extension.
    fs::write(dirs[2].join("SET.M3U8"), "three.cue\n").unwrap();

    let mut args = vec!["--mode", "optical"];
    for dir in &dirs {
        args.extend(["-i", dir.to_str().unwrap()]);
    }
    args.extend(["-o", archive.to_str().unwrap()]);
    run_cli(&args);

    let stdout = stdout_of(&["-i", archive.to_str().unwrap(), "-m"]);
    let listed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let groups: Vec<(&str, &serde_json::Value)> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|disc| (disc["filename"].as_str().unwrap(), &disc["group"]))
        .collect();
    // The archive lists discs by name.
    assert_eq!(
        groups,
        [
            ("one.bin", &serde_json::json!(1)),
            ("three.bin", &serde_json::json!(2)),
            ("two.bin", &serde_json::Value::Null),
        ]
    );

    // The list shows the same groups, with "-" for a disc in none.
    let table = stdout_of(&["-i", archive.to_str().unwrap(), "-l"]);
    let rows: Vec<&str> = table.lines().skip(2).collect();
    let row = |index: usize, group: &str, sectors: u32, name: &str| {
        let size = human_bytes::human_bytes(f64::from(sectors * 2352));
        format!("{index}\t| {group}\t| {size} | {name}")
    };
    assert_eq!(
        rows,
        [
            row(1, "1", 300, "one.bin"),
            row(2, "2", 320, "three.bin"),
            row(3, "-", 310, "two.bin"),
        ],
        "stdout:\n{table}"
    );
}

/// Copies the committed v2.1 SSMC fixture into `dir` with the byte at
/// `offset` set to `value`, and returns the copy's path.
fn patched_fixture(dir: &Path, offset: usize, value: u8) -> PathBuf {
    let mut bytes = fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/compat/v2.1/roms.ssmc"),
    )
    .unwrap();
    bytes[offset] = value;

    let path = dir.join("patched.ssmc");
    fs::write(&path, &bytes).unwrap();
    path
}

/// Runs the CLI, expecting it to report an error, and returns everything it
/// printed.
fn failure_output(args: &[&str]) -> String {
    let output = cli_output(args);
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(reported_error(&output), "sprite-shrink {args:?}:\n{printed}");
    printed
}

/*`--list` read the table of contents at the length the header gives, so a
damaged length that stayed inside the file read up to the whole archive
before decoding failed. Now it's refused from the format data first.*/
#[test]
fn listing_refuses_a_toc_length_that_runs_into_the_data() {
    let tmp = TempDir::new().unwrap();
    let mut bytes = fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/compat/v2.1/roms.ssmc"),
    )
    .unwrap();
    let header = parse_file_header(&bytes[..36]).unwrap();
    // enc_toc_length is the u32 at byte 28: run the TOC to the file's end.
    let to_end = u32::try_from(bytes.len()).unwrap() - header.enc_toc_offset;
    bytes[28..32].copy_from_slice(&to_end.to_le_bytes());
    let archive = tmp.path().join("damaged.ssmc");
    fs::write(&archive, &bytes).unwrap();

    let printed = failure_output(&["-i", archive.to_str().unwrap(), "--list"]);
    assert!(
        printed.contains("past the start of the stored data"),
        "output:\n{printed}"
    );
}

#[test]
fn library_errors_are_reported_with_their_detail() {
    let tmp = TempDir::new().unwrap();
    let out_dir = tmp.path().join("extract");
    fs::create_dir_all(&out_dir).unwrap();
    let archive = patched_fixture(tmp.path(), 0, b'X');

    let printed = failure_output(&[
        "-i",
        archive.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "-e",
        "1",
    ]);

    // The library's own message, not only the stage that failed.
    assert!(
        printed.contains("File Magic Number is invalid"),
        "output:\n{printed}"
    );
}

#[test]
fn a_damaged_chunk_stops_extraction() {
    let tmp = TempDir::new().unwrap();
    let out_dir = tmp.path().join("extract");
    fs::create_dir_all(&out_dir).unwrap();

    // The last chunk in the fixture ends at the end of the file. A flipped
    // bit 140 bytes from the end still decodes, to the wrong bytes.
    let fixture = fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/compat/v2.1/roms.ssmc"),
    )
    .unwrap();
    let offset = fixture.len() - 140;
    let archive = patched_fixture(tmp.path(), offset, fixture[offset] ^ 1);

    let printed = failure_output(&[
        "-i",
        archive.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "-e",
        "1-3",
    ]);
    assert!(
        printed.contains("Chunk failed its integrity check"),
        "output:\n{printed}"
    );

    // The file being written is removed, not left half written.
    let left: Vec<_> = fs::read_dir(&out_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().ends_with(".tmp"))
        .collect();
    assert_eq!(left, Vec::<std::ffi::OsString>::new());
}

#[test]
fn verify_passes_every_fixture_archive() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for dir in ["baseline", "compat/v2.1"] {
        for name in ["roms.ssmc", "disc.ssmd"] {
            let archive = fixtures.join(dir).join(name);
            let printed =
                stdout_of(&["-i", archive.to_str().unwrap(), "--verify"]);
            assert!(
                printed.contains("no errors found"),
                "{dir}/{name}:\n{printed}"
            );
        }
    }
}

/*Each flipped byte is in the compressed data, 140 bytes from the end of
the SSMC fixture (a chunk that decodes to the wrong bytes) and 1000 from
the end of the SSMD one (a data chunk whose hash doesn't match).*/
#[test]
fn a_damaged_archive_fails_verification() {
    let tmp = TempDir::new().unwrap();
    for (name, from_end, entry) in
        [("roms.ssmc", 140, "other game.bin"), ("disc.ssmd", 1000, "disc.bin")]
    {
        let mut bytes = fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/compat/v2.1")
                .join(name),
        )
        .unwrap();
        let offset = bytes.len() - from_end;
        bytes[offset] ^= 1;
        let archive = tmp.path().join(name);
        fs::write(&archive, &bytes).unwrap();

        let printed =
            failure_output(&["-i", archive.to_str().unwrap(), "--verify"]);
        assert!(
            printed.contains(&format!("{entry} failed verification")),
            "{name}:\n{printed}"
        );
    }
}

/// Runs the CLI with its config folder inside `home`, so it reads and writes
/// its config file there. Windows ignores `XDG_CONFIG_HOME`, so the tests
/// that use this would read the account's own config there. The cache and
/// data folders are inside `home` too, but only on Linux.
#[cfg(unix)]
fn output_with_config_in(home: &Path, args: &[&str]) -> std::process::Output {
    cli_command()
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_DATA_HOME", home.join("data"))
        .args(["--disable-logging", "--threads", "1"])
        .args(args)
        .output()
        .unwrap()
}

/*A log folder that couldn't be created panicked in tracing-appender,
which is what a home directory that can't be written to does. A regular
file where the data folder should be fails the same way, even as root.
Linux only: `directories` reads XDG_DATA_HOME there.*/
#[test]
#[cfg(target_os = "linux")]
fn a_log_folder_that_cant_be_created_is_warned_about() {
    let tmp = TempDir::new().unwrap();
    let not_a_folder = tmp.path().join("data");
    fs::write(&not_a_folder, b"").unwrap();
    let archive = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/compat/v2.1/roms.ssmc");

    let output = cli_command()
        .env("XDG_DATA_HOME", &not_a_folder)
        .args(["--ignore-config", "-i", archive.to_str().unwrap(), "-l"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr:\n{stderr}");
    assert!(
        stderr.contains("nothing is logged to a file"),
        "stderr:\n{stderr}"
    );
}

/*A config folder that couldn't be created stopped the run with the error's
Debug form. The file it would have written holds only the defaults, so
they're used, with a warning. Not on Windows, which ignores
XDG_CONFIG_HOME.*/
#[test]
#[cfg(unix)]
fn a_config_folder_that_cant_be_created_falls_back_to_the_defaults() {
    let tmp = TempDir::new().unwrap();
    let not_a_folder = tmp.path().join("config");
    fs::write(&not_a_folder, b"").unwrap();
    let archive = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/compat/v2.1/roms.ssmc");

    let output = cli_command()
        .env("XDG_CONFIG_HOME", &not_a_folder)
        .args(["--disable-logging", "-i", archive.to_str().unwrap(), "-l"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr:\n{stderr}");
    assert!(stderr.contains("default settings are used"), "stderr:\n{stderr}");
}

#[test]
#[cfg(unix)]
fn json_output_in_the_config_lists_as_json() {
    let tmp = TempDir::new().unwrap();
    let archive = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/compat/v2.1/roms.ssmc");
    let archive = archive.to_str().unwrap();
    let list = ["-i", archive, "-l"];

    // The first run writes the default config.
    let table = output_with_config_in(tmp.path(), &list);
    assert!(table.status.success());
    let config =
        tmp.path().join("config/spriteshrink/SpriteShrink-config.toml");
    let text = fs::read_to_string(&config).unwrap();
    assert!(text.contains("json_output = false"), "{text}");
    let text = text.replace("json_output = false", "json_output = true");
    fs::write(&config, text).unwrap();

    let json = output_with_config_in(tmp.path(), &list);
    assert!(json.status.success());
    assert_eq!(
        String::from_utf8_lossy(&json.stdout),
        stdout_of(&["-i", archive, "-m"]),
    );
    assert_ne!(json.stdout, table.stdout);

    // Compression still works: the setting doesn't switch to `-m` mode.
    let input_dir = tmp.path().join("input");
    fs::create_dir_all(&input_dir).unwrap();
    for (name, data) in rom_set() {
        fs::write(input_dir.join(name), data).unwrap();
    }
    let new_archive = tmp.path().join("new.ssmc");
    let compressed = output_with_config_in(
        tmp.path(),
        &[
            "-i",
            input_dir.to_str().unwrap(),
            "-o",
            new_archive.to_str().unwrap(),
        ],
    );
    assert!(
        compressed.status.success(),
        "{}",
        String::from_utf8_lossy(&compressed.stderr)
    );
    assert!(new_archive.exists());
}

#[test]
fn unknown_hash_type_stops_extraction_and_listing() {
    let tmp = TempDir::new().unwrap();
    let out_dir = tmp.path().join("extract");
    fs::create_dir_all(&out_dir).unwrap();
    // `hash_type` is the header byte at offset 18.
    let archive = patched_fixture(tmp.path(), 18, 3);
    let archive = archive.to_str().unwrap();

    let extract = ["-i", archive, "-o", out_dir.to_str().unwrap(), "-e", "1"];
    let list = ["-i", archive, "--list"];
    for args in [&extract[..], &list[..]] {
        let printed = failure_output(args);
        assert!(
            printed.contains("Unsupported hash type 3 in the archive header"),
            "sprite-shrink {args:?}:\n{printed}"
        );
    }
    assert!(fs::read_dir(&out_dir).unwrap().next().is_none());
}

#[test]
fn unknown_format_id_is_reported_for_every_read_mode() {
    let tmp = TempDir::new().unwrap();
    let out_dir = tmp.path().join("extract");
    fs::create_dir_all(&out_dir).unwrap();
    // `format_id` is the little-endian u16 at header bytes 20..22. The hash
    // type byte is left valid, so a message naming it would be wrong.
    let archive = patched_fixture(tmp.path(), 20, 7);
    let archive = archive.to_str().unwrap();

    let extract = ["-i", archive, "-o", out_dir.to_str().unwrap(), "-e", "1"];
    let list = ["-i", archive, "--list"];
    let metadata = ["-i", archive, "--metadata"];
    for args in [&extract[..], &list[..], &metadata[..]] {
        let printed = failure_output(args);
        assert!(
            printed.contains("Unsupported format ID 7 in the archive header"),
            "sprite-shrink {args:?}:\n{printed}"
        );
    }
    assert!(fs::read_dir(&out_dir).unwrap().next().is_none());
}

/// Format 1.x archives have the same magic number as 2.x ones but a
/// different layout, and used to fail later with a misleading decode error.
#[test]
fn a_format_1_archive_is_reported_as_unsupported_by_every_read_mode() {
    let tmp = TempDir::new().unwrap();
    let out_dir = tmp.path().join("extract");
    fs::create_dir_all(&out_dir).unwrap();
    // The major version's low byte: 2.1 becomes 1.1.
    let archive = patched_fixture(tmp.path(), 10, 1);
    let archive = archive.to_str().unwrap();

    let extract = ["-i", archive, "-o", out_dir.to_str().unwrap(), "-e", "1"];
    let list = ["-i", archive, "--list"];
    let metadata = ["-i", archive, "--metadata"];
    for args in [&extract[..], &list[..], &metadata[..]] {
        let printed = failure_output(args);
        assert!(
            printed.contains("Archive format 1.1 is not supported."),
            "sprite-shrink {args:?}:\n{printed}"
        );
    }
    assert!(fs::read_dir(&out_dir).unwrap().next().is_none());
}

/// Two small, unrelated ROMs in `dir/input`, returned as that folder.
fn two_roms(dir: &Path) -> PathBuf {
    let input_dir = dir.join("input");
    fs::create_dir_all(&input_dir).unwrap();
    fs::write(input_dir.join("a.bin"), tiled_bytes(0x5EED_3101, 4 * 1024))
        .unwrap();
    fs::write(input_dir.join("b.bin"), tiled_bytes(0x5EED_3102, 4 * 1024))
        .unwrap();
    input_dir
}

#[test]
fn rejected_arguments_exit_with_failure() {
    let tmp = TempDir::new().unwrap();
    let input_dir = two_roms(tmp.path());
    let existing = tmp.path().join("existing.ssmc");
    fs::write(&existing, b"keep me").unwrap();

    // The unit tests check each rejection `validate_args` makes. This checks
    // that `main` stops on one with a failure, before writing anything.
    // `-o existing` writes `existing.ssmc` too, so it's refused the same way.
    for output in [existing.clone(), tmp.path().join("existing")] {
        let printed = failure_output(&[
            "-i",
            input_dir.to_str().unwrap(),
            "-o",
            output.to_str().unwrap(),
        ]);
        assert!(printed.contains("File already exists"), "output:\n{printed}");
        assert_eq!(fs::read(&existing).unwrap(), b"keep me");
    }
}

/*The report used to name a lowercase file the config isn't in, so on a
case-sensitive file system it couldn't show the line, and it never showed
the parser's reason.*/
#[cfg(unix)]
#[test]
fn a_config_value_of_the_wrong_type_is_shown_with_its_line_and_reason() {
    let tmp = TempDir::new().unwrap();
    let input_dir = two_roms(tmp.path());
    let config_dir = tmp.path().join("config/spriteshrink");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("SpriteShrink-config.toml"),
        "compression_level = \"high\"\n",
    )
    .unwrap();

    let output = output_with_config_in(
        tmp.path(),
        &[
            "-i",
            input_dir.to_str().unwrap(),
            "-o",
            tmp.path().join("out.ssmc").to_str().unwrap(),
        ],
    );

    assert!(reported_error(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    for expected in
        ["line 1, column 21", "compression_level = \"high\"", "expected u8"]
    {
        assert!(stderr.contains(expected), "no {expected:?} in:\n{stderr}");
    }
}

/*The warning for an unknown key went through the logger, whose console
output is stdout, ahead of the JSON.*/
#[cfg(unix)]
#[test]
fn an_unknown_config_key_is_warned_about_on_stderr() {
    let tmp = TempDir::new().unwrap();
    let config_dir = tmp.path().join("config/spriteshrink");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("SpriteShrink-config.toml"),
        "compresion_level = 5\n",
    )
    .unwrap();
    let archive = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/compat/v2.1/roms.ssmc");
    let metadata = ["-i", archive.to_str().unwrap(), "-m"];

    let output = output_with_config_in(tmp.path(), &metadata);

    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), stdout_of(&metadata));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown setting \"compresion_level\""),
        "stderr:\n{stderr}"
    );
}

/// `-o` gets the archive's extension appended unless it already ends in
/// it, and a bare name is written to the current folder without `-f`.
#[test]
fn the_archive_is_named_after_the_output_path() {
    let tmp = TempDir::new().unwrap();
    let input_dir = two_roms(tmp.path());

    for (output, written) in [
        ("roms", "roms.ssmc"),
        ("set.v2", "set.v2.ssmc"),
        ("upper.SSMC", "upper.SSMC"),
    ] {
        let result = cli_command()
            .current_dir(tmp.path())
            .args(["--ignore-config", "--disable-logging", "--threads", "1"])
            .args(["-i", input_dir.to_str().unwrap(), "-o", output])
            .output()
            .unwrap();
        assert!(
            !reported_error(&result),
            "-o {output}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            tmp.path().join(written).is_file(),
            "-o {output} didn't write {written}"
        );
    }
}

/// These are checked in `run` and the extractors, after folders have been
/// expanded into files, so `validate_args` and its unit tests don't see
/// them.
#[test]
fn inputs_and_outputs_run_cannot_use_are_rejected() {
    let tmp = TempDir::new().unwrap();
    let roms = two_roms(tmp.path());
    let empty = tmp.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let missing = tmp.path().join("missing");
    let baseline =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/baseline");
    let [roms, empty, missing, roms_archive, disc_archive] = [
        roms,
        empty,
        missing,
        baseline.join("roms.ssmc"),
        baseline.join("disc.ssmd"),
    ]
    .map(|path| path.to_str().unwrap().to_owned());
    let new_archive = format!("{missing}/out.ssmc");

    let cases: [(&str, Vec<&str>, &str); 6] = [
        (
            "extraction from a folder of two files",
            vec!["-i", &roms, "-o", &empty, "-e", "1"],
            "Only one input file is supported for extraction",
        ),
        (
            "listing an empty folder",
            vec!["-i", &empty, "-l"],
            "The provided input paths contain no files.",
        ),
        (
            "listing a folder of two files",
            vec!["-i", &roms, "-l"],
            "Metadata flag does not support ingesting directories.",
        ),
        (
            "compression into a missing folder",
            vec!["-i", &roms, "-o", &new_archive],
            "Provided output path does not exist.",
        ),
        (
            "SSMC extraction into a missing folder",
            vec!["-i", &roms_archive, "-o", &missing, "-e", "1"],
            "Provided output path does not exist.",
        ),
        (
            "SSMD extraction into a missing folder",
            vec!["-i", &disc_archive, "-o", &missing, "-e", "1"],
            "Provided output path does not exist.",
        ),
    ];

    for (case, args, message) in cases {
        let printed = failure_output(&args);
        assert!(printed.contains(message), "{case}, output:\n{printed}");
        assert!(!Path::new(&missing).exists(), "{case} created the folder");
    }
}

#[test]
fn an_archive_with_an_unsafe_name_is_refused_by_every_read_mode() {
    for name in ["../x", "a\u{1b}[2J"] {
        let tmp = TempDir::new().unwrap();
        let input_dir = tmp.path().join("input");
        fs::create_dir_all(&input_dir).unwrap();
        fs::write(input_dir.join(stand_in_for(name)), tiled_bytes(1, 4096))
            .unwrap();
        fs::write(input_dir.join("b.bin"), tiled_bytes(2, 4096)).unwrap();
        let built = tmp.path().join("built.ssmc");
        run_cli(&[
            "-i",
            input_dir.to_str().unwrap(),
            "-o",
            built.to_str().unwrap(),
        ]);
        let archive = tmp.path().join("unsafe.ssmc");
        fs::write(&archive, with_name(&fs::read(&built).unwrap(), name))
            .unwrap();
        let out_dir = tmp.path().join("extract");
        fs::create_dir_all(&out_dir).unwrap();

        let archive = archive.to_str().unwrap();
        let extract =
            ["-i", archive, "-o", out_dir.to_str().unwrap(), "-e", "1"];
        let list = ["-i", archive, "--list"];
        let metadata = ["-i", archive, "--metadata"];
        for args in [&extract[..], &list[..], &metadata[..]] {
            let printed = failure_output(args);
            assert!(
                printed.contains(&format!("Entry name {name:?} can't")),
                "sprite-shrink {args:?}:\n{printed}"
            );
            assert!(!printed.contains('\u{1b}'), "{args:?}:\n{printed}");
        }
        assert!(fs::read_dir(&out_dir).unwrap().next().is_none(), "{name:?}");
        assert!(!tmp.path().join("x").exists(), "{name:?}");
    }
}

/// An archive whose entries differ only in case would write one over the
/// other on Windows and macOS, so extraction refuses it before writing
/// anything, `--force` or not.
#[test]
fn an_archive_whose_names_clash_is_refused() {
    let tmp = TempDir::new().unwrap();
    let input_dir = tmp.path().join("input");
    fs::create_dir_all(&input_dir).unwrap();
    fs::write(input_dir.join("a.bin"), tiled_bytes(1, 4096)).unwrap();
    fs::write(input_dir.join(stand_in_for("A.BIN")), tiled_bytes(2, 4096))
        .unwrap();
    let built = tmp.path().join("built.ssmc");
    run_cli(&[
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        built.to_str().unwrap(),
    ]);
    let archive = tmp.path().join("clash.ssmc");
    fs::write(&archive, with_name(&fs::read(&built).unwrap(), "A.BIN"))
        .unwrap();
    let out_dir = tmp.path().join("extract");
    fs::create_dir_all(&out_dir).unwrap();

    for force in [&[][..], &["-f"][..]] {
        let args = [
            "-i",
            archive.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "-e",
            "1-2",
        ];
        let printed = failure_output(&[&args[..], force].concat());
        assert!(
            printed.contains("two files to one name"),
            "{force:?}:\n{printed}"
        );
        assert!(fs::read_dir(&out_dir).unwrap().next().is_none(), "{force:?}");
    }
}

/// Extraction writes `a.bin` through a temp file. Files already in the
/// output folder under names a temp file once used, a link among them, are
/// left alone.
#[test]
fn files_already_in_the_output_folder_are_left_alone() {
    let tmp = TempDir::new().unwrap();
    let input_dir = two_roms(tmp.path());
    let archive = tmp.path().join("roms.ssmc");
    run_cli(&[
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    let out_dir = tmp.path().join("extract");
    fs::create_dir_all(&out_dir).unwrap();
    fs::write(out_dir.join("a.tmp"), b"keep me").unwrap();
    let victim = tmp.path().join("victim");
    fs::write(&victim, b"keep me too").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&victim, out_dir.join("a.bin.tmp")).unwrap();

    extract_first(&archive, &out_dir);

    assert_eq!(fs::read(out_dir.join("a.tmp")).unwrap(), b"keep me");
    assert_eq!(fs::read(&victim).unwrap(), b"keep me too");
    #[cfg(unix)]
    assert!(out_dir.join("a.bin.tmp").is_symlink());
    assert_eq!(
        fs::read(out_dir.join("a.bin")).unwrap(),
        fs::read(input_dir.join("a.bin")).unwrap()
    );
}

/// Extraction replaces a file that is already in the output folder only
/// with `-f`. Without it, the run is refused before anything is written,
/// so `b.bin`, which isn't there yet, isn't written either.
#[test]
fn extraction_replaces_an_existing_file_only_with_force() {
    let tmp = TempDir::new().unwrap();
    let input_dir = two_roms(tmp.path());
    let archive = tmp.path().join("roms.ssmc");
    run_cli(&[
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    let out_dir = tmp.path().join("extract");
    fs::create_dir_all(&out_dir).unwrap();
    let existing = out_dir.join("a.bin");
    fs::write(&existing, b"my edited copy").unwrap();
    let args = [
        "-i",
        archive.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "-e",
        "1-2",
    ];

    let printed = failure_output(&args);
    assert!(
        printed.contains("already in the output folder"),
        "output:\n{printed}"
    );
    assert!(printed.contains("a.bin"), "output:\n{printed}");
    assert_eq!(fs::read(&existing).unwrap(), b"my edited copy");
    assert!(!out_dir.join("b.bin").exists(), "b.bin was written");

    run_cli(&[&args[..], &["-f"]].concat());
    for name in ["a.bin", "b.bin"] {
        assert_eq!(
            fs::read(out_dir.join(name)).unwrap(),
            fs::read(input_dir.join(name)).unwrap()
        );
    }
}

/// A file name Windows can't use is refused before anything is compressed,
/// not by the archive writer at the end. Unix only: Windows can't create
/// the input either.
#[cfg(unix)]
#[test]
fn an_input_name_other_systems_cannot_use_is_refused_up_front() {
    let tmp = TempDir::new().unwrap();
    let input_dir = two_roms(tmp.path());
    fs::write(input_dir.join("a:b.bin"), tiled_bytes(3, 4096)).unwrap();
    let archive = tmp.path().join("roms.ssmc");

    let printed = failure_output(&[
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);

    assert!(
        printed.contains("a:b.bin can't be archived. Entry name \"a:b.bin\""),
        "output:\n{printed}"
    );
    assert!(!archive.exists());
}

#[test]
fn a_skipped_subfolder_is_not_called_a_symbolic_link() {
    let tmp = TempDir::new().unwrap();
    let input_dir = two_roms(tmp.path());
    let nested = input_dir.join("nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("c.bin"), tiled_bytes(0x5EED_3103, 4 * 1024))
        .unwrap();
    let archive = tmp.path().join("roms.ssmc");

    let output = cli_output(&[
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!reported_error(&output), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let skipped = "folders inside an input folder aren't searched";
    // Warnings go to stderr, so `--list` and `--metadata` JSON stays clean.
    assert!(stderr.contains(skipped), "stderr:\n{stderr}");
    assert!(!stderr.contains("symbolic link"), "stderr:\n{stderr}");
    assert!(!stdout.contains(skipped), "stdout:\n{stdout}");

    // Only the two top-level files were archived.
    let list = stdout_of(&["-i", archive.to_str().unwrap(), "--list"]);
    assert!(list.contains("a.bin") && list.contains("b.bin"), "{list}");
    assert!(!list.contains("c.bin"), "{list}");
}

/// Writes a blank Mode 2 data disc of `sectors` sectors to `dir` as
/// `<title>.cue` pointing at `disc.bin`, and returns the image.
fn write_blank_disc(dir: &Path, title: &str, sectors: usize) -> Vec<u8> {
    fs::create_dir_all(dir).unwrap();
    let image = vec![0_u8; sectors * 2352];
    fs::write(dir.join("disc.bin"), &image).unwrap();
    fs::write(
        dir.join(format!("{title}.cue")),
        "FILE \"disc.bin\" BINARY\n\
         \x20 TRACK 01 MODE2/2352\n\
         \x20   INDEX 01 00:00:00\n",
    )
    .unwrap();
    image
}

#[test]
fn an_audio_only_disc_is_archived_and_extracted() {
    let tmp = TempDir::new().unwrap();
    let input_dir = tmp.path().join("input");
    let out_dir = tmp.path().join("extract");
    let archive = tmp.path().join("audio.ssmd");
    fs::create_dir_all(&input_dir).unwrap();
    fs::create_dir_all(&out_dir).unwrap();

    // Two seconds of PCM, with no data sector to read a header from.
    let image = tiled_bytes(0xA0D1_0001, 150 * 2352);
    let cue = "FILE \"disc.bin\" BINARY\n\
               \x20 TRACK 01 AUDIO\n\
               \x20   INDEX 01 00:00:00\n";
    fs::write(input_dir.join("disc.bin"), &image).unwrap();
    fs::write(input_dir.join("disc.cue"), cue).unwrap();

    run_cli(&[
        "--mode",
        "optical",
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    extract_first(&archive, &out_dir);

    let extracted = fs::read(out_dir.join("disc.bin")).unwrap();
    assert_bytes_eq(&extracted, &image, "disc.bin");
    assert_eq!(
        fs::read_to_string(out_dir.join("disc.cue")).unwrap(),
        crlf(cue)
    );

    // Again without -f: both files are there, and both are named.
    let printed = failure_output(&[
        "-i",
        archive.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "-e",
        "1",
    ]);
    assert!(
        printed.contains("disc.bin") && printed.contains("disc.cue"),
        "output:\n{printed}"
    );
}

/*Built without regex's unicode-perl tables, the CUE patterns spell out
Unicode whitespace; a no-break or ideographic space between words still
separates them. A dropped PREGAP would be missing from the extracted CUE.
Only a run of the CLI's tests on their own (as CI does) builds regex with
the release features; a workspace run adds the Unicode tables.*/
#[test]
fn unicode_spaces_separate_cue_words() {
    let tmp = TempDir::new().unwrap();
    let input_dir = tmp.path().join("input");
    let out_dir = tmp.path().join("extract");
    let archive = tmp.path().join("audio.ssmd");
    fs::create_dir_all(&input_dir).unwrap();
    fs::create_dir_all(&out_dir).unwrap();

    let image = tiled_bytes(0xA0D1_0002, 300 * 2352);
    let spaced = "FILE \"disc.bin\"\u{A0}BINARY\n\
                  \x20 TRACK 01 AUDIO\n\
                  \x20   INDEX 01 00:00:00\n\
                  \x20 TRACK\u{3000}02 AUDIO\n\
                  \x20   PREGAP\u{A0}00:02:00\n\
                  \x20   INDEX 01\u{2003}00:02:00\n";
    let plain =
        spaced.replace(|c: char| c.is_whitespace() && !c.is_ascii(), " ");
    fs::write(input_dir.join("disc.bin"), &image).unwrap();
    fs::write(input_dir.join("disc.cue"), spaced).unwrap();

    run_cli(&[
        "--mode",
        "optical",
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    extract_first(&archive, &out_dir);

    assert_bytes_eq(
        &fs::read(out_dir.join("disc.bin")).unwrap(),
        &image,
        "disc.bin",
    );
    assert_eq!(
        fs::read_to_string(out_dir.join("disc.cue")).unwrap(),
        crlf(&plain)
    );
}

/// An Enhanced CD: audio in the first session, data in the second, each
/// in its own file.
const TWO_SESSION_CUE: &str = "REM SESSION 01\n\
    FILE \"track1.bin\" BINARY\n\
    \x20 TRACK 01 AUDIO\n\
    \x20   INDEX 01 00:00:00\n\
    REM LEAD-OUT 01:30:00\n\
    REM SESSION 02\n\
    REM LEAD-IN 01:00:00\n\
    REM PREGAP 00:02:00\n\
    FILE \"track2.bin\" BINARY\n\
    \x20 TRACK 02 MODE2/2352\n\
    \x20   INDEX 01 00:00:00\n";

#[test]
fn a_disc_in_two_files_is_extracted_joined_or_per_track() {
    let tmp = TempDir::new().unwrap();
    let input_dir = tmp.path().join("input");
    let joined_dir = tmp.path().join("joined");
    let split_dir = tmp.path().join("split");
    let archive = tmp.path().join("two.ssmd");
    fs::create_dir_all(&input_dir).unwrap();

    let data = vec![0_u8; 150 * 2352];
    let audio = tiled_bytes(0xA0D1_0002, 150 * 2352);
    fs::write(input_dir.join("track1.bin"), &data).unwrap();
    fs::write(input_dir.join("track2.bin"), &audio).unwrap();
    let cue = "FILE \"track1.bin\" BINARY\n\
               \x20 TRACK 01 MODE2/2352\n\
               \x20   INDEX 01 00:00:00\n\
               FILE \"track2.bin\" BINARY\n\
               \x20 TRACK 02 AUDIO\n\
               \x20   INDEX 01 00:00:00\n";
    fs::write(input_dir.join("disc.cue"), cue).unwrap();

    run_cli(&[
        "--mode",
        "optical",
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    /*With --low-memory the audio is read back from the second file, at
    its own offsets, so the archive must come out the same.*/
    let low_memory = tmp.path().join("low_memory.ssmd");
    run_cli(&[
        "--mode",
        "optical",
        "--low-memory",
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        low_memory.to_str().unwrap(),
    ]);
    assert_bytes_eq(
        &fs::read(&low_memory).unwrap(),
        &fs::read(&archive).unwrap(),
        "two.ssmd with --low-memory",
    );

    extract_first(&archive, &joined_dir);
    let joined = [data.clone(), audio.clone()].concat();
    let extracted = fs::read(joined_dir.join("disc.bin")).unwrap();
    assert_bytes_eq(&extracted, &joined, "disc.bin");
    assert_eq!(
        fs::read_to_string(joined_dir.join("disc.cue")).unwrap(),
        crlf(
            "FILE \"disc.bin\" BINARY\n\
             \x20 TRACK 01 MODE2/2352\n\
             \x20   INDEX 01 00:00:00\n\
             \x20 TRACK 02 AUDIO\n\
             \x20   INDEX 01 00:02:00\n"
        )
    );

    fs::create_dir_all(&split_dir).unwrap();
    run_cli(&[
        "-i",
        archive.to_str().unwrap(),
        "-o",
        split_dir.to_str().unwrap(),
        "-e",
        "1",
        "--split-bins",
    ]);
    // Named after the disc, as Redump names track files.
    let tracks =
        [("disc (Track 1).bin", &data), ("disc (Track 2).bin", &audio)];
    for (name, original) in tracks {
        assert_bytes_eq(
            &fs::read(split_dir.join(name)).unwrap(),
            original,
            name,
        );
    }
    assert_eq!(
        fs::read_to_string(split_dir.join("disc.cue")).unwrap(),
        crlf(
            &cue.replace("track1.bin", tracks[0].0)
                .replace("track2.bin", tracks[1].0)
        )
    );
    assert_eq!(fs::read_dir(&split_dir).unwrap().count(), 3);
}

/// With `--split-bins`, a disc whose sessions share one file is written
/// as that file: the sheet doesn't say whether the gap between sessions
/// is in it, so it can't be cut per track.
#[test]
fn a_disc_whose_sessions_share_a_file_is_not_cut_per_track() {
    let tmp = TempDir::new().unwrap();
    let input_dir = tmp.path().join("input");
    let out_dir = tmp.path().join("extract");
    let archive = tmp.path().join("enhanced.ssmd");
    fs::create_dir_all(&input_dir).unwrap();
    let image = vec![0_u8; 300 * 2352];
    fs::write(input_dir.join("enhanced.bin"), &image).unwrap();
    let cue = "REM SESSION 01\n\
               FILE \"enhanced.bin\" BINARY\n\
               \x20 TRACK 01 AUDIO\n\
               \x20   INDEX 01 00:00:00\n\
               REM SESSION 02\n\
               \x20 TRACK 02 MODE2/2352\n\
               \x20   INDEX 01 00:02:00\n";
    fs::write(input_dir.join("enhanced.cue"), cue).unwrap();
    run_cli(&[
        "--mode",
        "optical",
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);

    fs::create_dir_all(&out_dir).unwrap();
    let output = cli_output(&[
        "-i",
        archive.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "-e",
        "1",
        "--split-bins",
    ]);
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !reported_error(&output)
            && printed.contains("sessions share a file")
            && printed.contains("extracted as its original files"),
        "output:\n{printed}"
    );
    assert_bytes_eq(
        &fs::read(out_dir.join("enhanced.bin")).unwrap(),
        &image,
        "enhanced.bin",
    );
    assert_eq!(
        fs::read_to_string(out_dir.join("enhanced.cue")).unwrap(),
        crlf(cue)
    );
}

/*Optical auto-tune chunks the classified discs again for each window
size, and with --low-memory keeps the best trial instead of chunking
once more; both archives must extract to the disc.*/
#[test]
fn an_auto_tuned_disc_archive_extracts_the_disc() {
    let tmp = TempDir::new().unwrap();
    let input_dir = tmp.path().join("input");
    fs::create_dir_all(&input_dir).unwrap();
    let disc =
        [vec![0_u8; 150 * 2352], tiled_bytes(0xA0D1_0003, 150 * 2352)].concat();
    fs::write(input_dir.join("disc.bin"), &disc).unwrap();
    let cue = "FILE \"disc.bin\" BINARY\n\
               \x20 TRACK 01 MODE2/2352\n\
               \x20   INDEX 01 00:00:00\n\
               \x20 TRACK 02 AUDIO\n\
               \x20   INDEX 01 00:02:00\n";
    fs::write(input_dir.join("disc.cue"), cue).unwrap();

    for (name, extra) in
        [("memory", None), ("low_memory", Some("--low-memory"))]
    {
        let archive = tmp.path().join(format!("{name}.ssmd"));
        let out_dir = tmp.path().join(name);
        let mut args = vec![
            "--mode",
            "optical",
            "--auto-tune",
            "-i",
            input_dir.to_str().unwrap(),
            "-o",
            archive.to_str().unwrap(),
        ];
        args.extend(extra);
        run_cli(&args);
        extract_first(&archive, &out_dir);
        assert_bytes_eq(
            &fs::read(out_dir.join("disc.bin")).unwrap(),
            &disc,
            name,
        );
    }
}

/// A GD-ROM sheet with its area markers.
const GDROM_CUE: &str = "REM SINGLE-DENSITY AREA\n\
    FILE \"track1.bin\" BINARY\n\
    \x20 TRACK 01 MODE1/2352\n\
    \x20   INDEX 01 00:00:00\n\
    REM HIGH-DENSITY AREA\n\
    FILE \"track3.bin\" BINARY\n\
    \x20 TRACK 03 MODE1/2352\n\
    \x20   INDEX 01 00:00:00\n";

/// GD-ROMs and discs with sessions are split without `--split-bins`: a
/// joined GD-ROM isn't known to work in any emulator, and session times
/// mean different things in a joined sheet. Both discs here have a
/// `track1.bin`, which a valid archive allows, so they can't be extracted
/// into one folder.
#[test]
fn gdroms_and_discs_with_sessions_are_always_extracted_as_their_files() {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("discs.ssmd");
    let discs = [
        ("gdrom", GDROM_CUE, [("track1.bin", 150), ("track3.bin", 300)]),
        (
            "enhanced",
            TWO_SESSION_CUE,
            [("track1.bin", 150), ("track2.bin", 150)],
        ),
    ];
    let mut inputs = Vec::new();
    for (title, cue, files) in discs {
        let dir = tmp.path().join(title);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{title}.cue")), cue).unwrap();
        for (name, sectors) in files {
            fs::write(dir.join(name), vec![0_u8; sectors * 2352]).unwrap();
        }
        inputs.push(dir);
    }

    run_cli(&[
        "--mode",
        "optical",
        "-i",
        inputs[0].to_str().unwrap(),
        "-i",
        inputs[1].to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);

    let together = tmp.path().join("together");
    fs::create_dir_all(&together).unwrap();
    let printed = failure_output(&[
        "-i",
        archive.to_str().unwrap(),
        "-o",
        together.to_str().unwrap(),
        "-e",
        "1-2",
    ]);
    assert!(
        printed.contains("extract each disc into its own folder")
            && !printed.contains("damaged"),
        "output:\n{printed}"
    );

    // Discs are numbered in name order.
    for (title, cue, files) in discs {
        let index = if title == "enhanced" { "1" } else { "2" };
        let out_dir = tmp.path().join(format!("{title}_out"));
        fs::create_dir_all(&out_dir).unwrap();
        run_cli(&[
            "-i",
            archive.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "-e",
            index,
        ]);
        for (name, sectors) in files {
            assert_bytes_eq(
                &fs::read(out_dir.join(name)).unwrap(),
                &vec![0_u8; sectors * 2352],
                name,
            );
        }
        assert_eq!(
            fs::read_to_string(out_dir.join(format!("{title}.cue"))).unwrap(),
            crlf(cue),
            "{title}"
        );
    }
}

/// A FILE name with a folder in it is read when compressing, but can't be
/// written back as it was. A CD's extracted files are named after the
/// disc, so it doesn't matter there; a GD-ROM, only extracted as its
/// original files, isn't archived.
#[test]
fn a_file_name_with_a_folder_rules_out_only_a_gdrom() {
    let tmp = TempDir::new().unwrap();
    let input_dir = tmp.path().join("input");
    let out_dir = tmp.path().join("extract");
    let archive = tmp.path().join("nested.ssmd");
    fs::create_dir_all(input_dir.join("tracks")).unwrap();
    let image = vec![0_u8; 150 * 2352];
    fs::write(input_dir.join("tracks/disc.bin"), &image).unwrap();
    fs::write(
        input_dir.join("disc.cue"),
        "FILE \"tracks/disc.bin\" BINARY\n\
         \x20 TRACK 01 MODE2/2352\n\
         \x20   INDEX 01 00:00:00\n",
    )
    .unwrap();

    run_cli(&[
        "--mode",
        "optical",
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    fs::create_dir_all(&out_dir).unwrap();
    run_cli(&[
        "-i",
        archive.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "-e",
        "1",
        "--split-bins",
    ]);
    // One track, so one file named as the joined BIN is.
    assert_bytes_eq(
        &fs::read(out_dir.join("disc.bin")).unwrap(),
        &image,
        "disc.bin",
    );

    // A GD-ROM is only extracted as its files, so one whose names can't be
    // written back is refused before it's compressed.
    let gdrom = GDROM_CUE.replace("track3.bin", "tracks/disc.bin");
    fs::write(input_dir.join("disc.cue"), gdrom).unwrap();
    fs::write(input_dir.join("track1.bin"), vec![0_u8; 150 * 2352]).unwrap();
    let gdrom_archive = tmp.path().join("gdrom.ssmd");
    let printed = failure_output(&[
        "--mode",
        "optical",
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        gdrom_archive.to_str().unwrap(),
    ]);
    assert!(
        printed.contains("can't be archived")
            && printed.contains("only extracted as their original files"),
        "output:\n{printed}"
    );
    assert!(!gdrom_archive.exists());
}

#[test]
fn both_modes_write_128_bit_archives_on_request() {
    let tmp = TempDir::new().unwrap();
    let out_dir = tmp.path().join("extract");
    let roms = tmp.path().join("roms.ssmc");
    let disc = tmp.path().join("disc.ssmd");
    let input_dir = two_roms(tmp.path());
    let disc_dir = tmp.path().join("disc");
    let image = write_blank_disc(&disc_dir, "disc", 300);

    run_cli(&[
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        roms.to_str().unwrap(),
        "-b",
        "128",
    ]);
    run_cli(&[
        "--mode",
        "optical",
        "-i",
        disc_dir.to_str().unwrap(),
        "-o",
        disc.to_str().unwrap(),
        "-b",
        "128",
    ]);

    for archive in [&roms, &disc] {
        let bytes = fs::read(archive).unwrap();
        let header = parse_file_header(&bytes[..36]).unwrap();
        assert_eq!(
            header.hash_type,
            HASH_TYPE_XXH3_128,
            "{}",
            archive.display()
        );
    }

    fs::create_dir_all(&out_dir).unwrap();
    run_cli(&[
        "-i",
        roms.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "-e",
        "1-2",
    ]);
    extract_first(&disc, &out_dir);
    for name in ["a.bin", "b.bin"] {
        assert_bytes_eq(
            &fs::read(out_dir.join(name)).unwrap(),
            &fs::read(input_dir.join(name)).unwrap(),
            name,
        );
    }
    assert_bytes_eq(
        &fs::read(out_dir.join("disc.bin")).unwrap(),
        &image,
        "disc.bin",
    );
}

#[test]
fn discs_from_different_folders_read_their_own_bin_files() {
    let tmp = TempDir::new().unwrap();
    let out_dir = tmp.path().join("extract");
    let archive = tmp.path().join("discs.ssmd");
    fs::create_dir_all(&out_dir).unwrap();

    // Both CUE sheets name `disc.bin`; only the folder tells them apart.
    let first_dir = tmp.path().join("first");
    let second_dir = tmp.path().join("second");
    let one = write_blank_disc(&first_dir, "one", 300);
    let two = write_blank_disc(&second_dir, "two", 320);

    run_cli(&[
        "--mode",
        "optical",
        "-i",
        first_dir.to_str().unwrap(),
        "-i",
        second_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    run_cli(&[
        "-i",
        archive.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "-e",
        "1-2",
    ]);

    assert_bytes_eq(&fs::read(out_dir.join("one.bin")).unwrap(), &one, "one");
    assert_bytes_eq(&fs::read(out_dir.join("two.bin")).unwrap(), &two, "two");
}

/// The only CLI test of a CUE sheet the parser refuses, so it also covers
/// parse errors in general stopping the run.
#[test]
fn a_cue_sheet_the_parser_refuses_stops_the_run_before_anything_is_written() {
    let tmp = TempDir::new().unwrap();
    let input_dir = tmp.path().join("input");
    let archive = tmp.path().join("disc.ssmd");
    write_blank_disc(&input_dir, "disc", 300);
    fs::write(
        input_dir.join("disc.cue"),
        "REM SESSION 02\n\
         FILE \"disc.bin\" BINARY\n\
         \x20 TRACK 01 MODE2/2352\n\
         \x20   INDEX 01 00:00:00\n",
    )
    .unwrap();

    let printed = failure_output(&[
        "--mode",
        "optical",
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    assert!(
        printed.contains("The session lines are out of order"),
        "output:\n{printed}"
    );
    assert!(!archive.exists());
}

/// CUE sheets saved as Shift-JIS or Windows-1252 aren't UTF-8. The CLI
/// used to abort on them. Text in dropped lines such as TITLE doesn't
/// matter; a FILE name that isn't UTF-8 is reported with the path it
/// looked for.
#[test]
fn a_cue_sheet_that_is_not_utf8_is_read() {
    let tmp = TempDir::new().unwrap();

    let titled = tmp.path().join("titled");
    write_blank_disc(&titled, "game", 300);
    let mut sheet = b"TITLE \"\x83Q\x81[\x83\x80\"\n".to_vec();
    sheet.extend(fs::read(titled.join("game.cue")).unwrap());
    fs::write(titled.join("game.cue"), sheet).unwrap();
    let archive = tmp.path().join("titled.ssmd");
    run_cli(&[
        "--mode",
        "optical",
        "-i",
        titled.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    assert!(archive.exists());

    let named = tmp.path().join("named");
    fs::create_dir_all(&named).unwrap();
    fs::write(
        named.join("game.cue"),
        b"FILE \"g\xffme.bin\" BINARY\n\
          \x20 TRACK 01 MODE2/2352\n\
          \x20   INDEX 01 00:00:00\n",
    )
    .unwrap();
    let printed = failure_output(&[
        "--mode",
        "optical",
        "-i",
        named.to_str().unwrap(),
        "-o",
        tmp.path().join("named.ssmd").to_str().unwrap(),
    ]);
    assert!(
        printed.contains("g\u{FFFD}me.bin") && !printed.contains("panicked"),
        "output:\n{printed}"
    );
}

#[test]
fn optical_mode_without_cue_files_says_what_is_missing() {
    let tmp = TempDir::new().unwrap();
    let input_dir = tmp.path().join("input");
    let archive = tmp.path().join("discs.ssmd");
    fs::create_dir_all(&input_dir).unwrap();
    // Two BIN images and no CUE sheet to describe them.
    for name in ["one.bin", "two.bin"] {
        fs::write(input_dir.join(name), vec![0_u8; 300 * 2352]).unwrap();
    }

    let printed = failure_output(&[
        "--mode",
        "optical",
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    assert!(
        printed.contains("Optical mode needs a .cue file for each disc"),
        "output:\n{printed}"
    );
    assert!(!printed.contains("internal logic error"), "output:\n{printed}");
    assert!(!archive.exists());
}

#[test]
fn an_auto_tuned_archive_extracts_the_original_files() {
    let tmp = TempDir::new().unwrap();
    let input_dir = tmp.path().join("input");
    let archive = tmp.path().join("roms.ssmc");
    let out_dir = tmp.path().join("extract");
    fs::create_dir_all(&input_dir).unwrap();
    fs::create_dir_all(&out_dir).unwrap();
    let files = rom_set();
    for (name, data) in &files {
        fs::write(input_dir.join(name), data).unwrap();
    }

    run_cli(&[
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
        "--auto-tune",
    ]);

    let range = format!("1-{}", files.len());
    run_cli(&[
        "-i",
        archive.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "-e",
        &range,
    ]);
    for (name, data) in &files {
        let extracted = fs::read(out_dir.join(name)).unwrap();
        assert_bytes_eq(&extracted, data, name);
    }
}

#[test]
fn auto_tune_handles_too_little_data_for_a_dictionary() {
    let tmp = TempDir::new().unwrap();
    let input_dir = two_roms(tmp.path());
    let archive = tmp.path().join("roms.ssmc");
    let out_dir = tmp.path().join("extract");
    fs::create_dir_all(&out_dir).unwrap();

    // Two 4 KiB ROMs cut into too few chunks to train a dictionary on, so
    // every auto-tune estimate has to work without one.
    let stdout = stdout_of(&[
        "-i",
        input_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
        "--auto-tune",
    ]);
    assert!(stdout.contains(NO_DICTIONARY_NOTE), "stdout:\n{stdout}");

    run_cli(&[
        "-i",
        archive.to_str().unwrap(),
        "-o",
        out_dir.to_str().unwrap(),
        "-e",
        "1-2",
    ]);
    for name in ["a.bin", "b.bin"] {
        let extracted = fs::read(out_dir.join(name)).unwrap();
        let original = fs::read(input_dir.join(name)).unwrap();
        assert_bytes_eq(&extracted, &original, name);
    }
}

#[test]
fn files_sharing_a_name_are_rejected() {
    let tmp = TempDir::new().unwrap();
    let first = two_roms(&tmp.path().join("first"));
    let second = two_roms(&tmp.path().join("second"));
    let archive = tmp.path().join("roms.ssmc");

    let printed = failure_output(&[
        "-i",
        first.to_str().unwrap(),
        "-i",
        second.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    for name in ["a.bin", "b.bin"] {
        assert!(printed.contains(name), "output:\n{printed}");
    }
    assert!(printed.contains("duplicate file names"), "output:\n{printed}");
    assert!(!archive.exists());
}

/// The second disc's name differs only in case, which Windows and macOS
/// would extract over the first. (The ROM test above covers names that
/// are exactly the same.)
#[test]
fn discs_sharing_a_cue_name_are_rejected() {
    let tmp = TempDir::new().unwrap();
    let first_dir = tmp.path().join("first");
    let second_dir = tmp.path().join("second");
    write_blank_disc(&first_dir, "game", 300);
    write_blank_disc(&second_dir, "GAME", 320);
    let archive = tmp.path().join("discs.ssmd");

    let printed = failure_output(&[
        "--mode",
        "optical",
        "-i",
        first_dir.to_str().unwrap(),
        "-i",
        second_dir.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
    assert!(printed.contains("duplicate file names"), "output:\n{printed}");
    assert!(printed.contains("game"), "output:\n{printed}");
    assert!(!archive.exists());
}

#[test]
fn the_same_file_given_twice_is_not_a_conflict() {
    let tmp = TempDir::new().unwrap();
    let input_dir = two_roms(tmp.path());
    let archive = tmp.path().join("roms.ssmc");

    run_cli(&[
        "-i",
        input_dir.to_str().unwrap(),
        "-i",
        input_dir.join("a.bin").to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);
}

#[test]
fn input_order_does_not_change_the_archive() {
    let tmp = TempDir::new().unwrap();
    let input_dir = tmp.path().join("input");
    fs::create_dir_all(&input_dir).unwrap();
    let names = ["c.bin", "a.bin", "d.bin", "b.bin"];
    for (seed, name) in (0x5EED_2801..).zip(names) {
        fs::write(input_dir.join(name), tiled_bytes(seed, 8 * 1024)).unwrap();
    }

    // The folder in whatever order the filesystem lists it, then the files
    // one by one in two different orders.
    let path = |name: &str| input_dir.join(name).to_str().unwrap().to_string();
    let orders: [Vec<String>; 3] = [
        vec![input_dir.to_str().unwrap().to_string()],
        names.iter().map(|name| path(name)).collect(),
        names.iter().rev().map(|name| path(name)).collect(),
    ];
    let archives: Vec<Vec<u8>> = orders
        .iter()
        .enumerate()
        .map(|(i, inputs)| {
            let archive = tmp.path().join(format!("{i}.ssmc"));
            let mut args: Vec<&str> = Vec::new();
            for input in inputs {
                args.extend(["-i", input]);
            }
            args.extend(["-o", archive.to_str().unwrap()]);
            run_cli(&args);
            fs::read(&archive).unwrap()
        })
        .collect();

    assert_bytes_eq(&archives[1], &archives[0], "files in listed order");
    assert_bytes_eq(&archives[2], &archives[0], "files in reverse order");
}
