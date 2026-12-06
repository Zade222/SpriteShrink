//! Defines core data structures for the CLI application.
//!
//! This module centralizes the definitions of fundamental structs used across
//! the application's lifecycle. These structures facilitate communication
//! between threads and manage database interactions.

use std::{
    hash::Hash,
    path::PathBuf,
    sync::Arc,
};

use dashmap::DashMap;
use serde::{Serialize, Deserialize};

use sprite_shrink::{ChunkHasher, ChunkMap, Hashable};
use sprite_shrink_cd::{
    ContentBlock, DataChunkLayout, DiscFile, RleSectorMap, SubHeaderEntry
};


pub enum CacheBackend<H: Hash + Eq> {
    InMemory{
        map: Arc<DashMap<H, Vec<u8>, ChunkHasher>>,
        data_size: u64,
    },
    OnDisk {
        file_path: PathBuf,
        location_map: ChunkMap<H, LocationData>,
        current_offset: u64,
    },
}


pub struct CacheInfo {
    pub cache_path: PathBuf,
}

#[derive(Debug)]
pub enum CacheTarget {
    Data,
    Audio,
}

#[derive(Debug)]
pub struct DiscCompleteData<H: Hashable> {
    pub title: String,
    pub files: Vec<DiscFile>,
    pub lba_map: Vec<(u32, u32)>,
    pub rle_sector_map: RleSectorMap,
    pub audio_block_map: Vec<ContentBlock<H>>,
    pub data_stream_layout: Vec<DataChunkLayout<H>>,
    pub disc_exception_index: Vec<(u32, u32)>,
    pub subheader_index: Vec<SubHeaderEntry>,
    pub integrity_hash: u64,
}

pub struct LocationData{
    pub offset: u64,
    pub length: u32
}

#[derive(Debug)]
pub struct OpticalChunkMessage<H: Hashable> {
    pub cache_target: CacheTarget,
    pub chunk_hash: H,
    pub chunk_data: Vec<u8>,
}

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
    pub config_name: &'static str
}

/// Static instance of the application's project identifiers.
pub static APPIDENTIFIER: ProjectIdentifier =  ProjectIdentifier {
    qualifier: "",
    organization: "Zade222",
    application: "SpriteShrink",
    config_name: "SpriteShrink-config"
};

/// Represents the user-configurable settings for the SpriteShrink application.
///
/// This struct is automatically serialized to and deserialized from a TOML
/// configuration file, allowing users to persist their preferred settings
/// across sessions. It holds all parameters related to compression,
/// performance, and output formatting.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SpriteShrinkConfig {
    pub compression_level: u8,
    pub window_size: String,
    pub dictionary_size: String,
    pub hash_bit_length: u32,
    pub auto_tune: bool,
    pub autotune_timeout: u64,
    pub optimize_dictionary: bool,
    pub threads: usize,
    pub low_memory: bool,
    pub json_output: bool,
    pub log_retention_days: u16,
    pub quiet_output: bool,
    pub log_level: String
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
            optimize_dictionary: false,
            threads: 0,
            low_memory: false,
            log_retention_days: 7,
            quiet_output: false,
            log_level: "error".to_string()
        }
    }
}

