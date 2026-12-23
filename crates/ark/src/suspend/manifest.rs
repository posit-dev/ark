//
// manifest.rs
//
// Copyright (C) 2026 Posit Software, PBC. All rights reserved.
//
//

//! The JSON files of a suspend directory: `manifest.json`, read by Ark, and
//! `variables.json`, read by Ark and passed through to clients by the
//! supervisor.

use std::fs::File;
use std::io::BufReader;
use std::io::Write;
use std::path::Path;

use amalthea::comm::variables_comm::Variable;
use amalthea::wire::suspend::SkippedObject;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;

pub(crate) const MANIFEST_FILE: &str = "manifest.json";
pub(crate) const VARIABLES_FILE: &str = "variables.json";
pub(crate) const FORMAT_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub version: u32,
    pub ark_version: String,
    pub r_version: String,
    pub endian: String,
    pub compress: bool,
    pub execution_count: u32,
    pub objects: Vec<ManifestObject>,
    pub skipped: Vec<SkippedObject>,
}

/// A group of global bindings that share one value.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ManifestObject {
    pub key: String,
    pub names: Vec<String>,
    #[serde(deserialize_with = "u64_from_number")]
    pub bytes: u64,
    pub active: bool,
    /// References to this object from saved environments and other objects
    #[serde(default)]
    pub env_refs: u32,
    /// Objects this object refers to, which load with it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deps: Option<Vec<String>>,
    /// Directory of a failed object carried over from an earlier restore
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    /// Why a carried object failed to restore
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct VariablesFile {
    pub version: u32,
    pub variables: Vec<SavedVariable>,
}

/// A variables comm record as displayed at suspend time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SavedVariable {
    #[serde(flatten)]
    pub variable: Variable,
    pub disk_bytes: u64,
    pub children: Vec<Variable>,
    pub children_truncated: bool,
}

/// Accepts R's doubles as byte counts
fn u64_from_number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let number = serde_json::Number::deserialize(deserializer)?;
    match number.as_u64() {
        Some(value) => Ok(value),
        None => Ok(number.as_f64().unwrap_or(0.0) as u64),
    }
}

pub(crate) fn endian() -> &'static str {
    if cfg!(target_endian = "little") {
        "little"
    } else {
        "big"
    }
}

/// Writes `value` as JSON to `path`, synced to disk.
pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(&serde_json::to_vec(value)?)?;
    file.sync_all()?;
    Ok(())
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    let file = BufReader::new(File::open(path)?);
    Ok(serde_json::from_reader(file)?)
}
