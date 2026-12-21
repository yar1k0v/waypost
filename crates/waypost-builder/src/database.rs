//! The region database: a folder with `manifest.json` and one folder per
//! source (docs/region.md). Only the manifest says what counts. It is replaced
//! by a rename, so a run that fails leaves the database as it was.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::region::Wanted;
use crate::time::stamp;

/// Raise it when the files change, for example for another OSM filter: the next
/// prepare run then makes every source new.
/// 2: with the landmark file of an OSM extract.
pub const FORMAT: u32 = 2;
/// The records of a source besides OSM, one GeoJSON feature per line.
pub const PLACES: &str = "places.geojsonl";
/// The files that prep.sh makes from an OSM extract end so.
pub const STREETS: &str = ".streets.pbf";
pub const AREAS: &str = ".areas.geojsonseq";
pub const LANDMARKS: &str = ".landmarks.geojsonseq";
const MANIFEST: &str = "manifest.json";
const LOCK: &str = ".lock";

#[derive(Args)]
pub struct DatabaseArgs {
    /// Folder of the region database (default: `region` in WORK_DIR, which is
    /// /work when it is not set).
    #[arg(
        long,
        env = "WAYPOST_REGION_DB",
        value_name = "FOLDER",
        hide_env_values = true
    )]
    db: Option<String>,
}

impl DatabaseArgs {
    pub fn dir(&self) -> PathBuf {
        let set = |text: Option<String>| text.filter(|t| !t.trim().is_empty());
        match set(self.db.clone()) {
            Some(dir) => dir.into(),
            None => {
                let work = set(std::env::var("WORK_DIR").ok());
                Path::new(work.as_deref().unwrap_or("/work")).join("region")
            }
        }
    }
}

/// What the manifest says about one source.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    /// `osm`, or the format of the source.
    pub kind: String,
    pub folder: String,
    /// The host, or the path of an own file. Never the whole address.
    pub origin: String,
    pub address_sha256: String,
    /// Own files only.
    pub content_sha256: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// How old the data is, RFC 3339.
    pub data_date: Option<String>,
    pub prepared_at: String,
    pub records: u64,
    pub bytes: u64,
    pub attribution: Option<String>,
}

impl Entry {
    /// Same data: the name does not count, so a source can be renamed.
    pub fn is(&self, w: &Wanted, address_sha256: &str) -> bool {
        self.kind == w.kind && self.address_sha256 == address_sha256
    }
}

pub struct Database {
    dir: PathBuf,
    pub entries: Vec<Entry>,
    /// The folders that the manifest names, also one of another format.
    folders: Vec<String>,
    /// Held until the end of the run. The system frees it when the process ends.
    _lock: Option<File>,
}

enum Manifest {
    Missing,
    OtherFormat { format: u64, folders: Vec<String> },
    Read(Vec<Entry>),
}

impl Database {
    /// For the prepare run: nobody else may use the database. Removes what an
    /// interrupted run left.
    pub fn for_prepare(dir: &Path) -> Result<Database> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        // Before the first write: the folder can belong to another program.
        let manifest = read_manifest(dir)?;
        if matches!(manifest, Manifest::Missing) && !dir.join(LOCK).exists() {
            for item in fs::read_dir(dir)? {
                // A new disk has this folder.
                ensure!(
                    item?.file_name() == "lost+found",
                    "{} holds other files: the region database needs its own folder",
                    dir.display()
                );
            }
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(LOCK))
            .with_context(|| format!("opening the lock of {}", dir.display()))?;
        check_lock(lock.try_lock(), dir)?;
        let (entries, folders) = match read_manifest(dir)? {
            Manifest::Missing => (Vec::new(), Vec::new()),
            Manifest::OtherFormat { format, folders } => {
                println!(
                    "the region database has format {format}, this version makes format {FORMAT}: every source is prepared again"
                );
                (Vec::new(), folders)
            }
            Manifest::Read(entries) => {
                let folders = entries.iter().map(|e| e.folder.clone()).collect();
                (entries, folders)
            }
        };
        let db = Database {
            dir: dir.to_path_buf(),
            entries,
            folders,
            _lock: Some(lock),
        };
        db.remove_leftovers()?;
        Ok(db)
    }

    /// For the build: several may read at once, but not while a prepare run works.
    pub fn for_build(dir: &Path) -> Result<Database> {
        let lock = match File::open(dir.join(LOCK)) {
            Ok(file) => {
                check_lock(file.try_lock_shared(), dir)?;
                Some(file)
            }
            // A copy of a database has no lock file.
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e).context("opening the lock of the region database"),
        };
        Ok(Database {
            dir: dir.to_path_buf(),
            entries: entries(dir)?,
            folders: Vec::new(),
            _lock: lock,
        })
    }

    pub fn path(&self, folder: &str) -> PathBuf {
        self.dir.join(folder)
    }

    /// A new folder for one source. It counts once the manifest names it.
    pub fn new_folder(&self, name: &str) -> Result<(String, PathBuf)> {
        loop {
            let folder = format!("{name}.{}", stamp());
            let path = self.path(&folder);
            match fs::create_dir(&path) {
                Ok(()) => return Ok((folder, path)),
                // Prepared twice within one second.
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
            }
        }
    }

    /// Size of the data of one source, 0 when it cannot be read. Files that
    /// another program put beside the data do not count.
    pub fn bytes(&self, folder: &str) -> u64 {
        let of_osm = |name: &str| {
            [STREETS, AREAS, LANDMARKS]
                .iter()
                .any(|e| name.ends_with(e))
        };
        let ours = |name: &str| name == PLACES || of_osm(name);
        let items = fs::read_dir(self.path(folder)).into_iter().flatten();
        items
            .flatten()
            .filter(|item| ours(&item.file_name().to_string_lossy()))
            .filter_map(|item| Some(item.metadata().ok()?.len()))
            .sum()
    }

    /// Makes `entries` the content of the database and removes the rest.
    pub fn replace(&mut self, entries: Vec<Entry>) -> Result<()> {
        // The data goes to the disk before the manifest that names it.
        for e in entries.iter().filter(|e| !self.folders.contains(&e.folder)) {
            let path = self.path(&e.folder);
            sync_folder(&path)
                .with_context(|| format!("writing {} to the disk", path.display()))?;
        }
        let tmp = self.dir.join("manifest.json.tmp");
        let write = || -> std::io::Result<()> {
            let mut file = File::create(&tmp)?;
            let text = json!({ "format": FORMAT, "sources": &entries });
            file.write_all(format!("{text:#}\n").as_bytes())?;
            file.sync_all()?;
            fs::rename(&tmp, self.dir.join(MANIFEST))
        };
        write().context("writing the manifest of the region database")?;
        self.folders = entries.iter().map(|e| e.folder.clone()).collect();
        self.entries = entries;
        self.remove_leftovers()
    }

    /// Removes the folders of sources that the manifest does not name. Other
    /// files and folders are not ours and stay.
    pub fn remove_leftovers(&self) -> Result<()> {
        for item in fs::read_dir(&self.dir)? {
            let item = item?;
            let name = item.file_name().to_string_lossy().into_owned();
            if is_source_folder(&name) && !self.folders.contains(&name) && item.path().is_dir() {
                fs::remove_dir_all(item.path())
                    .with_context(|| format!("removing {}", item.path().display()))?;
            }
        }
        Ok(())
    }
}

/// The table of `waypost-builder show`.
pub fn show(dir: &Path) -> Result<()> {
    let head = ["name", "records", "date", "size", "origin", "credit"];
    let mut rows = vec![head.map(String::from)];
    for e in entries(dir)? {
        rows.push([
            e.name,
            e.records.to_string(),
            e.data_date.unwrap_or_else(|| "-".into()),
            format!("{:.1} MB", e.bytes as f64 / 1e6),
            e.origin,
            e.attribution.unwrap_or_else(|| "-".into()),
        ]);
    }
    let width = |i: usize| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0);
    let widths: Vec<usize> = (0..head.len()).map(width).collect();
    for row in &rows {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, w)| format!("{cell:<w$}"))
            .collect();
        println!("{}", cells.join("  ").trim_end());
    }
    Ok(())
}

/// The sources of a database that this version can read.
fn entries(dir: &Path) -> Result<Vec<Entry>> {
    match read_manifest(dir)? {
        Manifest::Read(entries) => Ok(entries),
        Manifest::Missing => bail!(
            "no region database in {}: run `prepare` first",
            dir.display()
        ),
        Manifest::OtherFormat { format, .. } => bail!(
            "the region database has format {format}, this version reads format {FORMAT}: `prepare` makes a new one"
        ),
    }
}

fn read_manifest(dir: &Path) -> Result<Manifest> {
    let path = dir.join(MANIFEST);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Manifest::Missing),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let not_ours = || {
        format!(
            "{} is damaged or of another program: the region database needs its own folder",
            path.display()
        )
    };
    let mut manifest: Value = serde_json::from_str(&text).with_context(not_ours)?;
    let format = manifest["format"].as_u64().with_context(not_ours)?;
    let sources = manifest["sources"].take();
    if format != u64::from(FORMAT) {
        let folders = sources
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| Some(s["folder"].as_str()?.to_string()))
            .collect();
        return Ok(Manifest::OtherFormat { format, folders });
    }
    let entries = serde_json::from_value(sources).with_context(not_ours)?;
    Ok(Manifest::Read(entries))
}

fn check_lock(result: Result<(), TryLockError>, dir: &Path) -> Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => bail!(
            "another run is using the region database {}: try again when it has ended",
            dir.display()
        ),
        Err(TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("locking the region database {}", dir.display()))
        }
    }
}

/// Returns when the files of a folder are on the disk, not only in memory.
fn sync_folder(path: &Path) -> std::io::Result<()> {
    for item in fs::read_dir(path)? {
        // Windows does this only for a file that is open for writing.
        let file = OpenOptions::new()
            .read(true)
            .write(cfg!(windows))
            .open(item?.path())?;
        file.sync_all()?;
    }
    if cfg!(unix) {
        File::open(path)?.sync_all()?;
    }
    Ok(())
}

/// `<name>.<UTC time>`, as `new_folder` makes it.
fn is_source_folder(name: &str) -> bool {
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    name.rsplit_once('.')
        .and_then(|(_, time)| time.strip_suffix('Z')?.split_once('T'))
        .is_some_and(|(day, time)| digits(day, 8) && digits(time, 6))
}

pub fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        match file.read(&mut buffer)? {
            0 => return Ok(hex(&hash.finalize())),
            n => hash.update(&buffer[..n]),
        }
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_run_leaves_the_database_as_it_was() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("region");
        let entry = |folder: String| Entry {
            folder,
            ..Entry::default()
        };
        let mut db = Database::for_prepare(&dir).unwrap();
        let (kept, path) = db.new_folder("a").unwrap();
        fs::write(path.join(PLACES), "x").unwrap();
        db.replace(vec![entry(kept.clone())]).unwrap();
        // FR-REG-3.4: a second run ends, the build waits for the end too.
        assert!(Database::for_prepare(&dir).is_err());
        assert!(Database::for_build(&dir).is_err());
        // FR-REG-3.2: a folder that no manifest names goes, other files stay.
        let (left, _) = db.new_folder("b").unwrap();
        fs::create_dir(dir.join("mine")).unwrap();
        drop(db);
        let db = Database::for_prepare(&dir).unwrap();
        assert_eq!(db.entries, [entry(kept.clone())]);
        assert!(!db.path(&left).exists() && db.path("mine").exists());
        assert_eq!(fs::read(db.path(&kept).join(PLACES)).unwrap(), b"x");
    }

    #[test]
    fn a_folder_with_other_files_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("photo.jpg"), "x").unwrap();
        let e = Database::for_prepare(tmp.path()).err().unwrap();
        assert!(e.to_string().contains("holds other files"), "{e}");
        // Many programs have a file with this name.
        let manifest = tmp.path().join(MANIFEST);
        for text in [r#"{"name":"app"}"#, r#"{"format":"1"}"#, "[1]", "x"] {
            fs::write(&manifest, text).unwrap();
            let e = Database::for_prepare(tmp.path()).err().unwrap();
            assert!(e.to_string().contains("another program"), "{e}");
            assert_eq!(fs::read_to_string(&manifest).unwrap(), text);
            assert!(!tmp.path().join(LOCK).exists());
        }
    }

    #[test]
    fn fr_reg_5_2_another_format_is_named_and_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let old = "a.20261221T134702Z";
        fs::create_dir(tmp.path().join(old)).unwrap();
        let text = format!(r#"{{"format":99,"sources":[{{"folder":"{old}","new":1}}]}}"#);
        fs::write(tmp.path().join(MANIFEST), text).unwrap();
        let e = Database::for_build(tmp.path()).err().unwrap().to_string();
        assert!(
            e.contains("format 99") && e.contains(&format!("format {FORMAT}")),
            "{e}"
        );
        // The old one stays until the new one is complete.
        let mut db = Database::for_prepare(tmp.path()).unwrap();
        assert!(db.entries.is_empty() && db.path(old).exists());
        db.replace(Vec::new()).unwrap();
        assert!(!db.path(old).exists());
        drop(db);
        assert!(Database::for_build(tmp.path()).is_ok());
    }
}
