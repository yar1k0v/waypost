//! Publishing an index as a new version.

use std::fs::File;
use std::path::Path;

use chrono::{DateTime, Utc};
use object_store::{ObjectStoreExt, PutPayload, WriteMultipart};
use sha2::{Digest, Sha256};
use waypost_core::format::IndexFile;

use crate::describe::{Op, describe, storage};
use crate::{CONCURRENCY, Info, Storage, StoreError};

#[derive(Debug)]
pub struct Published {
    pub version: String,
    /// Problems that did not stop the publish: a failed clean-up, a clock that is behind.
    pub warnings: Vec<String>,
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

impl Storage {
    /// Uploads `index` as a new version: the index file in parts, then the info
    /// file, then removes versions beyond `keep` (never `chosen`, never an
    /// upload of another run). A failed upload leaves the latest version as it was.
    pub fn publish(
        &self,
        index: &Path,
        settings_id: &str,
        keep: u32,
        chosen: Option<&str>,
    ) -> Result<Published, StoreError> {
        self.publish_at(index, settings_id, keep, chosen, Utc::now())
    }

    pub(crate) fn publish_at(
        &self,
        index: &Path,
        settings_id: &str,
        keep: u32,
        chosen: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Published, StoreError> {
        // One open file: the metadata, the hash and the upload all read the
        // same bytes, even when another run replaces the file at this path.
        let file = File::open(index)?;
        let index_file = IndexFile::from_file(&file)?;
        let meta = index_file.meta().clone();
        let bytes = index_file.bytes_all();
        let size = bytes.len() as u64;
        let sha256 = hex(&Sha256::digest(bytes));
        let version = format!("{}-{}", now.format("%Y%m%dT%H%M%SZ"), &sha256[..8]);
        let info = Info {
            size,
            sha256,
            settings_id: settings_id.to_string(),
            builder_version: meta.builder_version,
            data_date: meta.data_date,
        };
        let json = serde_json::to_vec(&info).expect("info serializes");
        self.rt.block_on(async {
            self.upload(bytes, &version).await?;
            // The index file is in the storage with the stated size before
            // the info file makes the version exist.
            self.check_index_file(&version, &info).await?;
            self.store
                .put(&self.object(&version, "json"), PutPayload::from(json))
                .await
                .map_err(storage(Op::WriteInfo))?;
            let mut warnings = Vec::new();
            self.clean_up(&version, keep.max(1) as usize, chosen, &mut warnings)
                .await;
            Ok(Published { version, warnings })
        })
    }

    /// `bytes` in parts of `chunk` bytes, `CONCURRENCY` at once. On an error
    /// the upload is aborted, so no parts are left to pay for.
    async fn upload(&self, bytes: &[u8], version: &str) -> Result<(), StoreError> {
        let upload = self
            .store
            .put_multipart(&self.object(version, "wpi"))
            .await
            .map_err(storage(Op::Upload))?;
        let mut writer = WriteMultipart::new_with_chunk_size(upload, self.chunk);
        for part in bytes.chunks(self.chunk) {
            if let Err(e) = writer.wait_for_capacity(CONCURRENCY).await {
                let _ = writer.abort().await;
                return Err(storage(Op::Upload)(e));
            }
            writer.write(part);
        }
        writer.finish().await.map_err(storage(Op::Upload))?;
        Ok(())
    }

    /// Removes old versions of this format, as in the design: keep the newest
    /// `keep`, the one just published and the chosen one; remove older ones,
    /// info file first; remove an index file without an info file only when it
    /// is older than the oldest kept version, so an upload of another run is
    /// safe. Every problem is a warning.
    async fn clean_up(
        &self,
        ours: &str,
        keep: usize,
        chosen: Option<&str>,
        warnings: &mut Vec<String>,
    ) {
        let listing = match self.list_folder().await {
            Ok(l) => l,
            Err(e) => {
                warnings.push(format!("the old versions were not cleaned up: {e}"));
                return;
            }
        };
        if let Some(latest) = listing.json.last().filter(|l| l.as_str() != ours) {
            warnings.push(format!(
                "published version {ours} is not the latest: {latest} is newer (clock of this run?)"
            ));
        }
        // The chosen version is protected only when it exists: a name that is
        // not stored may be a mistake, so nothing is removed in this run.
        if let Some(c) = chosen.filter(|c| !listing.json.contains(*c)) {
            warnings.push(format!(
                "WAYPOST_INDEX_VERSION names {c}, which is not stored: nothing was cleaned up"
            ));
            return;
        }
        let mut kept: Vec<&String> = listing.json.iter().rev().take(keep).collect();
        kept.extend(listing.json.get(ours));
        kept.extend(chosen.and_then(|c| listing.json.get(c)));
        let Some(oldest) = kept.iter().min().map(|s| s.to_string()) else {
            return;
        };
        for version in listing.json.iter().filter(|v| !kept.contains(v)) {
            self.remove(version, &["json", "wpi"], warnings).await;
        }
        for version in listing
            .wpi
            .iter()
            .filter(|v| !listing.json.contains(*v) && **v < oldest)
        {
            self.remove(version, &["wpi"], warnings).await;
        }
    }

    /// Deletes the files of a version in the order given. At the first failure
    /// it stops, so an index file whose info file could not be deleted stays:
    /// the version is then still complete.
    async fn remove(&self, version: &str, exts: &[&str], warnings: &mut Vec<String>) {
        for ext in exts {
            match self.store.delete(&self.object(version, ext)).await {
                Ok(()) | Err(object_store::Error::NotFound { .. }) => {}
                Err(e) => {
                    warnings.push(format!(
                        "could not remove {version}.{ext}: {}",
                        describe(Op::Delete, &e)
                    ));
                    break;
                }
            }
        }
    }
}
