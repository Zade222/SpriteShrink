//! Defines core data structures for the CLI application.
//!
//! This module holds the application's identifiers, which locate its
//! configuration and log folders, and its saved settings.

use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use sprite_shrink::DictionaryTraining;

/// Defines cross-platform identifiers for the application.
///
/// These fields are used by crates like `directories` to locate standard
/// paths for configuration, cache, and data directories in a way that
/// conforms to the conventions of each operating system.
#[derive(Debug, PartialEq, Eq)]
pub struct ProjectIdentifier {
    pub qualifier: &'static str,
    pub organization: &'static str,
    pub application: &'static str,
    pub config_name: &'static str,
}

/// Static instance of the application's project identifiers.
pub static APPIDENTIFIER: ProjectIdentifier = ProjectIdentifier {
    qualifier: "",
    organization: "Zade222",
    application: "SpriteShrink",
    config_name: "SpriteShrink-config",
};

/// How the compression dictionary is trained: `--dictionary-training`, and
/// `dictionary_training` in the config file. Each maps to the
/// [`DictionaryTraining`] level of the same name.
//
// The levels are described in the option's help text, not in doc comments
// here: clap shows doc comments on values only in its long help layout,
// which would change how every option in `--help` is shown.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Deserialize,
    Eq,
    PartialEq,
    Serialize,
    ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum TrainingLevel {
    #[default]
    Fast,
    Full,
    Optimize,
}

impl From<TrainingLevel> for DictionaryTraining {
    fn from(level: TrainingLevel) -> Self {
        match level {
            TrainingLevel::Fast => Self::Fast,
            TrainingLevel::Full => Self::Full,
            TrainingLevel::Optimize => Self::Optimize,
        }
    }
}

/// The application's user-configurable settings.
///
/// This struct is automatically serialized to and deserialized from a TOML
/// configuration file, allowing users to persist their preferred settings
/// across sessions. It holds all parameters related to compression,
/// performance, and output formatting.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool is an on/off key of the config file; enums would \
              change the file's format"
)]
pub struct SpriteShrinkConfig {
    pub compression_level: u8,
    pub window_size: String,
    pub dictionary_size: String,
    pub hash_bit_length: u32,
    pub auto_tune: bool,
    pub autotune_timeout: u64,
    pub dictionary_training: TrainingLevel,
    pub threads: usize,
    pub low_memory: bool,
    pub json_output: bool,
    pub log_retention_days: u16,
    pub quiet_output: bool,
    pub log_level: String,
}

impl Default for SpriteShrinkConfig {
    fn default() -> Self {
        Self {
            json_output: false,
            compression_level: 19,
            window_size: "2kb".to_string(),
            dictionary_size: "16kb".to_string(),
            hash_bit_length: 64,
            auto_tune: false,
            autotune_timeout: 15,
            dictionary_training: TrainingLevel::Fast,
            threads: 0,
            low_memory: false,
            log_retention_days: 7,
            quiet_output: false,
            log_level: "error".to_string(),
        }
    }
}
