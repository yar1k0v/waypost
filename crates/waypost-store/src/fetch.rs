//! Getting a version onto the disk, checked.

use std::fs::{self, File};
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures_util::{StreamExt, TryStreamExt, stream};
use object_store::ObjectStoreExt;
use sha2::{Digest, Sha256};

use crate::describe::{Op, storage};
use crate::publish::hex;
use crate::{CONCURRENCY, Info, Storage, StoreError, is_version};

#[derive(Debug)]
pub struct Fetched {
    pub version: String,
    /// The index file, `<dir>/v<format>/<version>.wpi`.
    pub path: PathBuf,
    pub size: u64,
    /// How long the download took; `None` when the file was already on the disk.
    pub download: Option<Duration>,
    /// Set when the storage gave no answer and an earlier download is served: the reason.
    pub fallback: Option<String>,
}

impl Storage {
    /// Makes sure the wanted version (`chosen`, else the latest) is in
    /// `<dir>/v<format>/`, complete and checked, and returns it.
    ///
    /// Only a storage that gives no answer or an error falls back to a
    /// download that is already on the disk; every other failure is returned.
    pub fn fetch(&self, dir: &Path, chosen: Option<&str>) -> Result<Fetched, StoreError> {
        match self.rt.block_on(self.fetch_wanted(dir, chosen)) {
            Err(StoreError::Storage(reason)) => self.fall_back(dir, chosen, reason),
            other => other,
        }
    }

    fn local_dir(&self, dir: &Path) -> PathBuf {
        dir.join(format!("v{}", self.format))
    }

    fn fall_back(
        &self,
        dir: &Path,
        chosen: Option<&str>,
        reason: String,
    ) -> Result<Fetched, StoreError> {
        let folder = self.local_dir(dir);
        let found = match chosen {
            Some(c) if is_version(c) => Some(c.to_string()),
            Some(_) => None,
            None => fs::read_dir(&folder)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().into_string().ok()?;
                    name.strip_suffix(".wpi").filter(|v| is_version(v))?;
                    Some(name.trim_end_matches(".wpi").to_string())
                })
                .max(),
        };
        let Some(version) = found else {
            return Err(StoreError::Storage(reason));
        };
        let path = folder.join(format!("{version}.wpi"));
        match fs::metadata(&path) {
            Ok(m) if m.is_file() => Ok(Fetched {
                version,
                path,
                size: m.len(),
                download: None,
                fallback: Some(reason),
            }),
            _ => Err(StoreError::Storage(reason)),
        }
    }

    async fn fetch_wanted(&self, dir: &Path, chosen: Option<&str>) -> Result<Fetched, StoreError> {
        let (version, info) = match chosen {
            Some(c) if !crate::is_version(c) => {
                return Err(StoreError::Missing {
                    version: c.to_string(),
                });
            }
            Some(c) => (c.to_string(), self.read_info(c).await?),
            None => self.latest_async().await?.ok_or(StoreError::NoVersion {
                format: self.format,
            })?,
        };
        let folder = self.local_dir(dir);
        let path = folder.join(format!("{version}.wpi"));
        if fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() == info.size) {
            return Ok(Fetched {
                version,
                path,
                size: info.size,
                download: None,
                fallback: None,
            });
        }
        // The index file first, so a short or missing file never looks like a
        // network problem.
        self.check_index_file(&version, &info).await?;
        fs::create_dir_all(&folder)?;
        remove_parts(&folder)?;
        self.make_room(dir, &version, &path, info.size)?;
        let started = Instant::now();
        let part = folder.join(format!("{version}.wpi.part"));
        if let Err(e) = self.download(&version, &info, &part).await {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
        fs::rename(&part, &path)?;
        Ok(Fetched {
            version,
            path,
            size: info.size,
            download: Some(started.elapsed()),
            fallback: None,
        })
    }

    /// Looks up the index file of a version: it must exist and have the size
    /// of the info file. Anything else is `Damaged`, a storage error is not.
    pub(crate) async fn check_index_file(
        &self,
        version: &str,
        info: &Info,
    ) -> Result<(), StoreError> {
        let damaged = |reason: String| StoreError::Damaged {
            version: version.to_string(),
            reason,
        };
        match self.store.head(&self.object(version, "wpi")).await {
            Ok(m) if m.size == info.size => Ok(()),
            Ok(m) => Err(damaged(format!(
                "index file has {} bytes, the info file says {}",
                m.size, info.size
            ))),
            Err(object_store::Error::NotFound { .. }) => {
                Err(damaged("index file is missing in the storage".into()))
            }
            Err(e) => Err(storage(Op::LookUp)(e)),
        }
    }

    /// Checks the free space; when it is short removes the older downloads and looks again.
    fn make_room(
        &self,
        dir: &Path,
        version: &str,
        target: &Path,
        needed: u64,
    ) -> Result<(), StoreError> {
        let folder = target.parent().unwrap_or(dir);
        let free = fs4::available_space(folder)?;
        if free >= needed {
            return Ok(());
        }
        remove_others(dir, target)?;
        let free = fs4::available_space(folder)?;
        if free >= needed {
            return Ok(());
        }
        Err(StoreError::NoSpace {
            version: version.to_string(),
            needed,
            free,
        })
    }

    /// Ranges of `chunk` bytes, `CONCURRENCY` at once and in order, into
    /// `part` while hashing. A wrong size or hash is `Damaged`.
    async fn download(&self, version: &str, info: &Info, part: &Path) -> Result<(), StoreError> {
        let damaged = |reason: String| StoreError::Damaged {
            version: version.to_string(),
            reason,
        };
        let mut file = File::create(part)?;
        let mut hasher = Sha256::new();
        let object = self.object(version, "wpi");
        let chunk = self.chunk as u64;
        let ranges: Vec<Range<u64>> = (0..info.size)
            .step_by(self.chunk)
            .map(|o| o..(o + chunk).min(info.size))
            .collect();
        let mut parts = stream::iter(ranges)
            .map(|range| {
                let object = &object;
                async move {
                    let want = range.end - range.start;
                    let bytes = self.store.get_range(object, range).await?;
                    Ok::<_, object_store::Error>((want, bytes))
                }
            })
            .buffered(CONCURRENCY);
        while let Some(item) = parts.try_next().await.map_err(|e| match e {
            object_store::Error::NotFound { .. } => {
                damaged("index file is missing in the storage".into())
            }
            e => storage(Op::Download)(e),
        })? {
            let (want, bytes) = item;
            if bytes.len() as u64 != want {
                return Err(damaged(format!(
                    "a range of {want} bytes came back with {}",
                    bytes.len()
                )));
            }
            hasher.update(&bytes);
            file.write_all(&bytes)?;
        }
        if !hex(&hasher.finalize()).eq_ignore_ascii_case(&info.sha256) {
            return Err(damaged("SHA-256 differs from the info file".into()));
        }
        file.sync_all()?;
        Ok(())
    }
}

/// Removes the unfinished downloads of one folder: `<version>.wpi.part`, no other name.
fn remove_parts(folder: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(folder)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.strip_suffix(".wpi.part").is_some_and(is_version) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// True for `v<digits>`.
fn is_format_folder(name: &str) -> bool {
    name.strip_prefix('v')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
}

/// Removes the downloads (`<version>.wpi`) and unfinished downloads
/// (`<version>.wpi.part`) of every `v<number>/` folder of `dir`, except
/// `keep`. Other names are never touched.
pub fn remove_others(dir: &Path, keep: &Path) -> std::io::Result<()> {
    for folder in fs::read_dir(dir)?.flatten() {
        let name = folder.file_name().to_string_lossy().into_owned();
        if !is_format_folder(&name) || !folder.path().is_dir() {
            continue;
        }
        for entry in fs::read_dir(folder.path())?.flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            let stem = file
                .strip_suffix(".wpi")
                .or_else(|| file.strip_suffix(".wpi.part"));
            let ours = keep.file_name() == Some(entry.file_name().as_os_str())
                && keep.parent().and_then(Path::file_name) == Some(folder.file_name().as_os_str());
            if stem.is_some_and(is_version) && !ours {
                fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}
