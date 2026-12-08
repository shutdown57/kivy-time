//! `MANIFEST`: what this data directory is and which features it uses.
//! Written as tmp + fsync + rename + dir fsync.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::fsutil;

/// On-disk format version this build writes.
pub const FORMAT_VERSION: u32 = 1;
/// Feature flags this build understands (none yet).
const KNOWN_FEATURES: &[&str] = &[];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format_version: u32,
    /// Unknown here is fine.
    #[serde(default)]
    pub compat: Vec<String>,
    /// Unknown here allows read-only use only.
    #[serde(default)]
    pub ro_compat: Vec<String>,
    /// Unknown here means this build must not open the directory.
    #[serde(default)]
    pub incompat: Vec<String>,
    pub shards: u16,
    pub engine: String,
    /// Routing hash; part of the format.
    pub hash: String,
    pub last_writer_version: String,
    pub created: String,
}

impl Manifest {
    /// Reads `MANIFEST`, or creates it for a new directory. `shards = 0`
    /// means: whatever the directory has, or the CPU count for a new one.
    ///
    /// # Errors
    /// A message for: unreadable/invalid file, unknown incompatible or
    /// read-only features, a newer format, a different shard count.
    pub fn open_or_create(dir: &Path, shards: u16, engine: &str) -> Result<Self, String> {
        let path = dir.join("MANIFEST");
        let version = env!("CARGO_PKG_VERSION").to_owned();
        if !path.exists() {
            let shards = if shards == 0 {
                default_shards()
            } else {
                shards
            };
            let m = Self {
                format_version: FORMAT_VERSION,
                compat: vec![],
                ro_compat: vec![],
                incompat: vec![],
                shards,
                engine: engine.into(),
                hash: "xxh3_64/seed0".into(),
                last_writer_version: version,
                created: jiff::Timestamp::now().to_string(),
            };
            m.save(dir)?;
            return Ok(m);
        }
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut m: Self =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let unknown = |v: &[String]| {
            v.iter()
                .filter(|f| !KNOWN_FEATURES.contains(&f.as_str()))
                .cloned()
                .collect::<Vec<_>>()
        };
        if m.engine != engine {
            return Err(format!(
                "data directory uses the {} engine, not {engine} (storage.engine)",
                m.engine
            ));
        }
        if let [f, ..] = unknown(&m.incompat).as_slice() {
            return Err(format!(
                "data directory uses feature {f:?}, which this version does not support"
            ));
        }
        if let [f, ..] = unknown(&m.ro_compat).as_slice() {
            return Err(format!(
                "data directory uses feature {f:?}; this version could only open it read-only, which is not implemented"
            ));
        }
        if m.format_version > FORMAT_VERSION {
            return Err(format!(
                "data directory format {} is newer than this version supports ({FORMAT_VERSION}); last written by kivy-time {}",
                m.format_version, m.last_writer_version
            ));
        }
        if shards != 0 && m.shards != shards {
            return Err(format!(
                "data directory has {} shards but {shards} were configured; run `kivy-time admin reshard --shards {shards}` or set storage.shards = {}",
                m.shards, m.shards
            ));
        }
        if m.last_writer_version != version {
            m.last_writer_version = version;
            m.save(dir)?;
        }
        Ok(m)
    }

    pub(crate) fn save(&self, dir: &Path) -> Result<(), String> {
        let text = serde_json::to_string_pretty(self).expect("manifest serializes");
        fsutil::atomic_write(&dir.join("MANIFEST"), text.as_bytes())
            .map_err(|e| format!("writing MANIFEST: {e}"))
    }
}

fn default_shards() -> u16 {
    std::thread::available_parallelism().map_or(1, |n| u16::try_from(n.get()).unwrap_or(u16::MAX))
}
