//! Defines core data structures for the CLI application.
//!
//! This module holds the application's identifiers, which locate its
//! configuration and log folders, and its saved settings.

use std::fmt;

use clap::ValueEnum;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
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

/// The priority compression, extraction and verification run at:
/// `priority` in the config file. The names mean the same on every system;
/// `utils::lower_priority` says what each one sets.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Priority {
    /// The priority the program was started with.
    Normal,
    /// Lower than other programs.
    #[default]
    Low,
    /// The lowest the system has.
    Lowest,
    /// A Linux nice value, from 0 to 19.
    Nice(u8),
}

impl Serialize for Priority {
    fn serialize<S: Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match self {
            Self::Normal => serializer.serialize_str("normal"),
            Self::Low => serializer.serialize_str("low"),
            Self::Lowest => serializer.serialize_str("lowest"),
            Self::Nice(nice) => serializer.serialize_u8(*nice),
        }
    }
}

/// Builds a [`Priority`] from the config file's value, which is a name or a
/// number. Serde calls the `visit_` method for the type of value it finds.
///
/// Written by hand because a derived untagged enum reports a bad value as
/// "did not match any variant", without saying what the choices are.
struct PriorityVisitor;

impl de::Visitor<'_> for PriorityVisitor {
    type Value = Priority;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str(
            "\"normal\", \"low\", \"lowest\" or a nice value from 0 to 19",
        )
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Priority, E> {
        match v {
            "normal" => Ok(Priority::Normal),
            "low" => Ok(Priority::Low),
            "lowest" => Ok(Priority::Lowest),
            _ => Err(E::invalid_value(de::Unexpected::Str(v), &self)),
        }
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Priority, E> {
        let Ok(nice) = u64::try_from(v) else {
            return Err(E::invalid_value(de::Unexpected::Signed(v), &self));
        };
        self.visit_u64(nice)
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Priority, E> {
        u8::try_from(v)
            .ok()
            .filter(|nice| *nice <= 19)
            .map(Priority::Nice)
            .ok_or_else(|| E::invalid_value(de::Unexpected::Unsigned(v), &self))
    }
}

impl<'de> Deserialize<'de> for Priority {
    fn deserialize<D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        deserializer.deserialize_any(PriorityVisitor)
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
    pub priority: Priority,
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
            priority: Priority::Low,
            low_memory: false,
            log_retention_days: 7,
            quiet_output: false,
            log_level: "error".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::{Priority, SpriteShrinkConfig};

    #[test]
    fn a_priority_is_a_name_or_a_nice_value() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        let load = |value: &str| {
            fs::write(&path, format!("priority = {value}\n")).unwrap();
            confy::load_path::<SpriteShrinkConfig>(&path)
                .map(|config| config.priority)
        };

        for (value, priority) in [
            ("\"normal\"", Priority::Normal),
            ("\"low\"", Priority::Low),
            ("\"lowest\"", Priority::Lowest),
            ("0", Priority::Nice(0)),
            ("19", Priority::Nice(19)),
        ] {
            assert_eq!(load(value).unwrap(), priority);
        }
        for value in ["\"high\"", "20", "-1", "true"] {
            let Err(confy::ConfyError::BadTomlData(error)) = load(value) else {
                panic!("{value} was accepted");
            };
            let message = error.message();
            assert!(message.contains("a nice value from 0 to 19"), "{message}");
        }
    }
}
