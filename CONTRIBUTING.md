# Contributing to SpriteShrink

We welcome contributions to SpriteShrink! This document outlines the guidelines for contributing to the project, from setting up your development environment to submitting pull requests.

## Table of Contents

1. [Getting Started](#1-getting-started)
   * [Prerequisites](#prerequisites)
   * [Cloning the Repository](#cloning-the-repository)
   * [Building the Project](#building-the-project)
2. [Contribution Workflow](#2-contribution-workflow)
   * [Forking the Repository](#forking-the-repository)
   * [Creating a Branch](#creating-a-branch)
   * [Making Changes](#making-changes)
   * [Commit Messages](#commit-messages)
   * [Submitting a Pull Request](#submitting-a-pull-request)
3. [Coding Standards](#3-coding-standards)
   * [Rustfmt](#rustfmt)
   * [Documentation](#documentation)
   * [Testing](#testing)
   * [Error Handling](#error-handling)
4. [Reporting Issues](#4-reporting-issues)
   * [Bug Reports](#bug-reports)
   * [Feature Requests](#feature-requests)
5. [Scope and Discussion Guidelines](#5-scope-and-discussion-guidelines)
   * [Staying On-Topic](#staying-on-topic)
   * [Repository Housekeeping](#repository-housekeeping)

## 1. Getting Started

### Prerequisites

To build and contribute to SpriteShrink, you will need:

* **Rust Toolchain:** Install Rust 1.95 or newer and Cargo using `rustup`. Follow the instructions on the [official Rust website](https://www.rust-lang.org/tools/install).
* **Platform-specific Build Tools:**
  * **Linux/Unix-like systems (including WSL):** `build-essential` (Debian/Ubuntu), "Development Tools" group (RHEL-based systems), or `base-devel` (Arch Linux), which provide a C compiler (GCC or Clang) and associated build utilities.
  * **macOS:** Xcode and its command-line tools.
  * **Windows:** Microsoft Visual C++ Build Tools (available as part of Visual Studio or standalone).

### Cloning the Repository

First, clone the SpriteShrink repository to your local machine:

```bash
git clone https://github.com/Zade222/SpriteShrink.git
cd SpriteShrink
```

### Building the Project

SpriteShrink is a Cargo workspace with three crates:

* `cli_application`: the `sprite-shrink` executable.
* `lib_sprite_shrink`: the core library (`sprite_shrink`), which handles chunking, deduplication, compression and the archive format.
* `lib_ss_cd`: the CD image library (`sprite_shrink_cd`), which handles CUE parsing, sector analysis and reconstruction, and FLAC audio compression for the `optical` mode.

You can build the entire project using a single Cargo command:

```bash
cargo build --release
```

This will compile the CLI application and both libraries in release mode.

## 2. Contribution Workflow

### Forking the Repository

If you plan to contribute, the first step is to fork the SpriteShrink repository on GitHub. This creates a copy of the repository under your GitHub account.

### Creating a Branch

After forking and cloning, create a new branch for your changes. Use a descriptive branch name (e.g., `feature/add-lzma-compression`, `fix/invalid-path-error`).

```bash
git checkout -b your-branch-name
```

### Making Changes

Implement your changes in your new branch. Remember to adhere to the [Coding Standards](#3-coding-standards) outlined below.

### Commit Messages

Write clear, concise, and descriptive commit messages. Follow the [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/) specification where applicable.

Examples:

* `feat: add LZMA compression algorithm`
* `fix: resolve invalid path error on Windows`
* `docs: update contributing guidelines`
* `refactor: improve chunking logic performance`

### Submitting a Pull Request

Once your changes are complete, tested, and formatted, push your branch to your forked repository:

```bash
git push origin your-branch-name
```

Then, go to the original SpriteShrink GitHub repository and open a new Pull Request (PR) from your branch.

When creating your PR, please describe what you changed and why, and check that you've followed all project guidelines (e.g., tested, updated documentation, followed formatting rules).

## 3. Coding Standards

### Rustfmt

The code is formatted with `rustfmt` from the stable toolchain, at 80 columns. The settings are in `rustfmt.toml`, and CI checks every pull request. Format your changes before you commit them:

```bash
cargo fmt --all
```

The fuzz targets are a separate workspace. If you change them, run `cargo fmt` in the `fuzz` folder too.

`rustfmt` on stable can't apply these rules, so follow them by hand:

* Wrap comments and long string literals at 80 characters.
* Group imports in this order, with a blank line between groups: the standard library, other crates, then this crate (`crate`, `super`). Write one `use` per crate.
* Inside the braces of a `use`, list constants first, then types, then everything else (functions, macros and modules), each in alphabetical order.

Use `#[rustfmt::skip]` only where the layout helps the reader, such as a table of bytes with a comment on each line.

### Documentation

All public items (functions, structs, enums, etc.) in the `lib_sprite_shrink` library must be documented in accordance with standard `rustdoc` conventions. This includes:

* A clear description of the item's purpose.
* Explanations for all parameters.
* Details on the return value.
* At least one working usage example (where applicable).

### Testing

Run the full test suite before submitting a pull request:

```bash
cargo test --workspace
```

CI runs the tests on Linux and Windows, in both debug and release mode, for every push and pull request. It also checks that the C headers compile as C and C++, runs the `lib_ss_cd` tests under QEMU on an emulated CPU without AVX2 so the non-AVX2 SIMD path is covered, and runs the tests of the `unsafe` code under Miri (see below).

The release profile aborts on panic, but tests need unwinding, so run the release tests the way CI does:

```bash
CARGO_PROFILE_RELEASE_PANIC=unwind cargo test --workspace --release
```

To run only part of the suite, filter by crate, test binary or module path:

```bash
cargo test -p sprite_shrink --test integration format_layout::
```

**Where tests go:**

* **Unit tests** go in a `#[cfg(test)] mod tests` at the bottom of the file they test. Use them for private functions, and to check which error variant a function returns.
* **Integration tests** go in `crates/<crate>/tests/integration/`. Each crate builds a single integration test binary from `main.rs`, which only declares modules, so add a new file there as a module. Integration tests use only the public API.
* Name tests `<unit>_<condition>_<expected>`, for example `parse_file_header_wrong_magic_returns_invalid_header`.

**Known bugs:** a test for a confirmed bug that isn't fixed yet is marked `#[ignore = "<what currently fails>"]`. Run these with `cargo test -- --ignored`. When you fix the bug, remove the `#[ignore]`.

**Lints:** CI fails on any Clippy warning, so run `cargo clippy --workspace --all-targets -- -D warnings` before submitting a pull request. `clippy.toml` allows `unwrap`, `expect`, indexing, `panic!` and `dbg!` in test code. Clippy only treats `#[test]` functions and `#[cfg(test)]` modules as test code, so declare each integration test module in `main.rs` with `#[cfg(test)]` to cover its helper functions too. For any other exception, use `#[expect(lint, reason = "...")]` rather than `#[allow]`.

**Unused dependencies:** CI also fails if a crate lists a dependency it doesn't use. Check with `CARGO_BUILD_WARNINGS=deny cargo check --workspace`, without `--all-targets`, which turns the check off. It doesn't cover dev-dependencies or the `fuzz/` crate.

**C headers:** `crates/lib_sprite_shrink/include/sprite_shrink.h` and `crates/lib_ss_cd/include/sprite_shrink_cd.h` are generated from the code with `cbindgen`, so don't edit them. The tests in `crates/c_headers` fail if they don't match the code. If you change the C API or its doc comments, regenerate them with `SPRITE_SHRINK_BLESS=1 cargo test -p sprite_shrink_c_headers` and commit them with the change.

**Baseline archives:** `crates/cli_application/tests/fixtures/baseline/` holds archives the CLI wrote from fixed generated input. The `baseline_archives` tests recompress that input and require identical bytes. If a change is meant to alter the archive bytes, regenerate the fixtures with `SPRITE_SHRINK_BLESS=1 cargo test -p sprite_shrink_application --test integration baseline_archives::` and commit them with the change.

**Benchmarks:** if a change touches sector reconstruction or the ECC code, compare its performance before and after:

```bash
cargo bench -p sprite_shrink_cd --bench sector_rebuild -- --save-baseline before
# apply your change, then:
cargo bench -p sprite_shrink_cd --bench sector_rebuild -- --baseline before
```

Differences of 1-2% are within run-to-run noise. For a smaller change, run the two builds alternately and pin them to one core (`taskset -c 2` on Linux).

To test the non-AVX2 path locally on Linux, install QEMU user-mode emulation and run:

```bash
CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="qemu-x86_64 -cpu Westmere" cargo test -p sprite_shrink_cd
```

**Miri:** every `unsafe` block needs a `// SAFETY:` comment and a test that runs under [Miri](https://github.com/rust-lang/miri), which reports undefined behaviour that normal tests can't see. CI runs the FFI tests and the ECC kernel tests under it. With a nightly toolchain that has the `miri` component:

```bash
export MIRIFLAGS=-Zmiri-symbolic-alignment-check
cargo +nightly miri test -p sprite_shrink --test integration ffi_smoke::
cargo +nightly miri test -p sprite_shrink_cd --lib -- \
    ecc::tests::ecc_kernel ecc::tests::calc_ecc_simd_inplace
```

Miri can't run zstd, which is C code, so tests that compress are marked `#[cfg_attr(miri, ignore = "...")]`. Miri is also much slower than a normal run; a test that loops over a lot of data can use less of it under `cfg!(miri)`, as long as it still reaches the same `unsafe` code.

**Fuzzing:** the `fuzz/` folder has cargo-fuzz targets for the archive readers, the CUE parser and sector analysis. They aren't run in CI. See [`fuzz/README.md`](fuzz/README.md) for how to run them and what to do with a crash.

**Mutation testing:** [cargo-mutants](https://mutants.rs/) changes the code in small ways and reports changes no test notices. It isn't run in CI, but it's a good check that a new test actually catches the bug it's for. `.cargo/mutants.toml` holds its settings. It doesn't mutate `unsafe` functions, so it says nothing about the FFI entry points.

### Error Handling

The `lib_sprite_shrink` library defines a single, public error enum (`SpriteShrinkError`) and module specific enums that represents all possible failure conditions. All public, fallible functions in the library must use this error type in their returned `Result`.

When implementing new functionality, ensure that errors are handled gracefully and propagated using this `SpriteShrinkError` or module specific enum where appropriate.

## 4. Reporting Issues

### Bug Reports

If you find a bug, please open a new issue on GitHub. When reporting a bug, please include:

* **Steps to reproduce:** Clear and concise instructions to replicate the issue.
* **Expected behavior:** What you expected to happen.
* **Actual behavior:** What actually happened, including any error messages or stack traces.
* **System information:** Your operating system, Rust version, and SpriteShrink version (if applicable).

### Feature Requests

If you have an idea for a new feature or enhancement, please open a new issue on GitHub. When requesting a feature, please include:

* **Description of the problem:** What problem does this feature solve?
* **Proposed solution:** A clear description of how you envision the feature working.
* **Use case examples:** How would this feature be used in practice?

## 5. Scope and Discussion Guidelines

This repository is dedicated to building and maintaining SpriteShrink. To keep signal-to-noise high and respect everyone's time, all issues, pull requests, and discussions must stay tied to using SpriteShrink, or to its codebase, documentation, licensing, compliance, or design trade-offs.

### Staying On-Topic

* **Keep discussions concrete and actionable.** Ground proposals, bug reports, policy questions, and code reviews in reproducible behavior, specific requirements, or project trade-offs.
* **No product promotion.** The project does not list, feature, or endorse products, including applications and other software that use SpriteShrink or its libraries. Naming your product is fine when it is context for a bug report or question.
* **Don't ask for, link to, or attach ROMs or disc images.** Describe the file instead, with its size and hash.
* **Avoid unrelated or abstract debate.** Project spaces are not forums for spam, unrelated current events, or broad philosophical debates detached from a specific change or requirement in this repository.
* **Critique the work, not the contributor.** Candid disagreement over architecture, licensing, or design choices is welcome; keep feedback direct, constructive, and focused on the work.

### Repository Housekeeping

Maintainers may mark comments as off-topic, lock threads, or close issues and pull requests that drift outside the project's scope or stop being productive. Routine locks and closures are standard housekeeping and do not imply a formal disciplinary action.

All participation is also governed by our [Code of Conduct](CODE_OF_CONDUCT.md), which covers behavioral expectations and how to report harassment or abuse.
