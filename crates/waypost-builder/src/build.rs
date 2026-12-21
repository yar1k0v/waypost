//! `waypost-builder build`: the index from the region database and the region
//! file alone, without network.

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use waypost_core::format::{BuildSettings, IndexWriter, Meta};
use waypost_core::model::sec;

use crate::areas::Areas;
use crate::database::{AREAS, Database, LANDMARKS, PLACES, STREETS};
use crate::extra::{self, Counts};
use crate::landmarks::{LandmarkSource, Landmarks};
use crate::region::{Data, Region};
use crate::sources::Source;
use crate::streets::Streets;
use crate::time::now_rfc3339;
use crate::{Tables, open};

pub const STREET_CELL: f64 = 0.005;
pub const ADMIN_CELL: f64 = 0.05;

/// The settings of an index with the default grid.
pub fn settings(region: &Region) -> BuildSettings {
    BuildSettings {
        street_cell: (STREET_CELL * 1e7).round() as i32,
        admin_cell: (ADMIN_CELL * 1e7).round() as i32,
        langs: region.languages.clone(),
    }
}

/// Reads the files of the region database into the tables of an index.
pub struct Reader<'a> {
    st: Streets,
    ar: Areas,
    /// Set when the region file has rules for landmarks.
    landmarks: Option<Landmarks<'a>>,
    tables: Tables,
}

impl<'a> Reader<'a> {
    pub fn new(region: &'a Region, settings: &BuildSettings) -> Reader<'a> {
        let rules = region.landmarks.as_ref();
        Reader {
            st: Streets::new(settings),
            ar: Areas::new(settings),
            landmarks: rules.map(|r| Landmarks::new(r, settings)),
            tables: Tables {
                langs: settings.langs.clone(),
                ..Tables::default()
            },
        }
    }

    /// Reads one OSM extract. Returns the number of records read so far, without
    /// the landmarks: how many there are depends on the rules.
    pub fn osm(&mut self, dir: &Path) -> Result<u64> {
        self.st
            .read(&file_with_ending(dir, STREETS)?, &mut self.tables)
            .context("reading streets")?;
        self.ar
            .read(&file_with_ending(dir, AREAS)?, &mut self.tables)
            .context("reading areas")?;
        if let Some(landmarks) = &mut self.landmarks {
            landmarks
                .read_osm(&file_with_ending(dir, LANDMARKS)?)
                .context("reading landmarks")?;
        }
        Ok(self.st.records() + self.ar.records())
    }

    /// Reads a source besides OSM. `dataset` is its number in the index.
    pub fn source(&mut self, dir: &Path, source: &Source, dataset: u8) -> Result<Counts> {
        let file = open(&dir.join(PLACES))?;
        extra::read(
            file,
            source,
            dataset,
            &mut self.st,
            &mut self.ar,
            &mut self.tables,
        )
    }

    /// Reads a source of landmarks. `dataset` is its number among these sources.
    pub fn landmark_source(
        &mut self,
        dir: &Path,
        source: &LandmarkSource,
        dataset: u8,
    ) -> Result<Counts> {
        let landmarks = self.landmarks.as_mut().context("no rules for landmarks")?;
        landmarks.read_source(open(&dir.join(PLACES))?, source, dataset)
    }
}

pub fn run(region: &Region, dir: &Path, out: &Path, settings: BuildSettings) -> Result<()> {
    let t0 = Instant::now();
    ensure!(
        settings.street_cell > 0 && settings.admin_cell > 0,
        "cell sizes must be positive"
    );
    let db = Database::for_build(dir)?;
    // All sources must be there before the first one is read.
    let mut found = Vec::new();
    for w in region.wanted() {
        let address = w.origin.address_sha256();
        let entry = db.entries.iter().find(|e| e.is(&w, &address));
        let entry = entry.with_context(|| {
            format!(
                "{} is not in the region database: run `prepare` first",
                w.label()
            )
        })?;
        found.push((w, entry));
    }

    let mut reader = Reader::new(region, &settings);
    let (mut sources, mut dates) = (Vec::new(), Vec::new());
    let (mut dataset, mut landmark_dataset) = (0, 0);
    for (w, entry) in found {
        let path = db.path(&entry.folder);
        let n = match w.data {
            Data::Osm => {
                reader.osm(&path).with_context(|| w.label())?;
                sources.push(format!("{}.osm.pbf", w.name));
                dates.extend(entry.data_date.clone());
                eprintln!("[{:>6.1}s] read {}", t0.elapsed().as_secs_f64(), w.name);
                continue;
            }
            Data::Gaps(source) => {
                dataset += 1;
                reader.source(&path, source, dataset)
            }
            Data::Landmarks(source) => {
                landmark_dataset += 1;
                reader.landmark_source(&path, source, landmark_dataset)
            }
        };
        let n = n.with_context(|| w.label())?;
        eprintln!(
            "[{:>6.1}s] read source {}: {} records, skipped {}",
            t0.elapsed().as_secs_f64(),
            w.name,
            n.kept,
            n.skipped
        );
    }

    let Reader {
        st,
        mut ar,
        landmarks,
        mut tables,
    } = reader;
    let mut w = IndexWriter::create(out)?;
    st.write(&mut w)?;
    eprintln!(
        "[{:>6.1}s] streets written: {}",
        t0.elapsed().as_secs_f64(),
        st.summary()
    );
    let area_summary = ar.summary();
    ar.write(&mut w)?;
    eprintln!(
        "[{:>6.1}s] areas written: {area_summary}",
        t0.elapsed().as_secs_f64()
    );
    if let Some(landmarks) = landmarks {
        landmarks.write(&mut w, &mut tables)?;
        eprintln!(
            "[{:>6.1}s] landmarks written: {}",
            t0.elapsed().as_secs_f64(),
            landmarks.summary()
        );
    }
    w.add(sec::NAMES, &tables.names.names)?;
    w.add(sec::NAME_ALTS, &tables.names.alts)?;
    w.add_bytes(sec::STRINGS, &tables.strings.into_bytes())?;
    dates.sort();
    let rules = region.landmarks.as_ref();
    let meta = Meta {
        builder_version: env!("CARGO_PKG_VERSION").to_string(),
        built_at: now_rfc3339(),
        sources,
        data_date: dates.pop(),
        settings,
        extra: region.sources.iter().map(|s| s.rule.clone()).collect(),
        landmarks: rules.map(|r| r.meta(&region.landmark_sources)),
        ..Default::default()
    };
    let path = w.finish(meta)?;
    let size = std::fs::metadata(&path)?.len();
    eprintln!(
        "[{:>6.1}s] wrote {} ({:.1} MB)",
        t0.elapsed().as_secs_f64(),
        path.display(),
        size as f64 / 1e6
    );
    Ok(())
}

fn file_with_ending(dir: &Path, ending: &str) -> Result<PathBuf> {
    let items = std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))?;
    for item in items {
        let path = item?.path();
        if path.to_string_lossy().ends_with(ending) {
            return Ok(path);
        }
    }
    bail!("no file *{ending} in {}", dir.display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Entry;

    #[test]
    fn fr_reg_5_3_a_source_that_is_not_prepared_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, index) = (tmp.path().join("region"), tmp.path().join("x.wpi"));
        std::fs::write(&index, "old").unwrap();
        let osm = "[[osm]]\nurl = \"https://example.org/x.osm.pbf\"\n";
        let source = "[[source]]\nname = \"places\"\nformat = \"geonames\"\nurl = \"https://example.org/p.zip\"\n";
        let region = Region::parse(&format!("{osm}{source}"), Path::new("")).unwrap();
        let build = || run(&region, &dir, &index, settings(&region));
        let e = build().unwrap_err().to_string();
        assert!(e.contains("run `prepare` first"), "{e}");
        let extract = &region.wanted()[0];
        let entry = Entry {
            kind: extract.kind.into(),
            address_sha256: extract.origin.address_sha256(),
            ..Entry::default()
        };
        let mut db = Database::for_prepare(&dir).unwrap();
        db.replace(vec![entry]).unwrap();
        drop(db);
        let e = build().unwrap_err().to_string();
        assert!(e.contains("source \"places\" is not in"), "{e}");
        assert_eq!(std::fs::read(&index).unwrap(), b"old");
    }
}
