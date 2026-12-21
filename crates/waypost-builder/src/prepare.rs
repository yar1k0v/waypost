//! `waypost-builder prepare`: brings the region database to what the region
//! file asks for. curl, 7z and osmium run in `fetch.sh` and `prep.sh`.

use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, ensure};

use crate::build::{Reader, settings};
use crate::database::{Database, Entry, PLACES};
use crate::extra;
use crate::landmarks::OSM_TAGS;
use crate::region::{Data, Origin, Region, Wanted};
use crate::sources::Format;
use crate::time::{http_date, now_rfc3339, rfc3339};

/// `fetch.sh` unpacks files with these endings.
const ARCHIVES: [&str; 3] = [".7z", ".zip", ".gz"];

pub fn run(region: &Region, dir: &Path, refresh: bool) -> Result<()> {
    let start = Instant::now();
    let wanted = region.wanted();
    // Own files first: a wrong path ends the run before any download.
    let contents = wanted
        .iter()
        .map(|w| w.origin.content_sha256().with_context(|| w.label()))
        .collect::<Result<Vec<_>>>()?;
    let mut db = Database::for_prepare(dir)?;
    let entries = match prepare_all(&db, region, &wanted, &contents, refresh) {
        Ok(entries) => entries,
        Err(e) => {
            // Frees the disk. The next run does it again, so an error here is no news.
            let _ = db.remove_leftovers();
            return Err(e);
        }
    };
    if entries != db.entries {
        db.replace(entries)?;
    }
    let bytes: u64 = db.entries.iter().map(|e| e.bytes).sum();
    println!(
        "region database {}: {} sources, {:.1} MB, {:.1} s",
        dir.display(),
        db.entries.len(),
        bytes as f64 / 1e6,
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

/// The new content of the database, in the order of the region file.
fn prepare_all(
    db: &Database,
    region: &Region,
    wanted: &[Wanted],
    contents: &[Option<String>],
    refresh: bool,
) -> Result<Vec<Entry>> {
    // A source with a missing or damaged file counts as not there.
    let old: Vec<&Entry> = db
        .entries
        .iter()
        .filter(|e| db.bytes(&e.folder) == e.bytes)
        .collect();
    let mut entries: Vec<Option<Entry>> = vec![None; wanted.len()];
    let mut nothing_new = true;
    // The other sources come first: a wrong address then fails before the long OSM steps.
    let sources = region.osm.len()..wanted.len();
    for i in sources.chain(0..region.osm.len()) {
        let (w, start) = (&wanted[i], Instant::now());
        let done: Vec<&Entry> = entries.iter().flatten().collect();
        let content = contents[i].as_deref();
        let step = next_step(w, content, refresh, &done, &old);
        let made = match step {
            Step::Keep(_) => Ok(None),
            Step::Ask(known) => prepare(db, region, w, content, Some(known)),
            Step::Get => prepare(db, region, w, content, None),
        };
        let made = made.with_context(|| w.label())?;
        let (mut entry, how) = match (made, step) {
            (None, Step::Keep(e) | Step::Ask(e)) => (e.clone(), "kept".to_string()),
            (made, _) => {
                nothing_new = false;
                let entry = made.with_context(|| format!("{}: no data came", w.label()))?;
                let how = match w.origin {
                    Origin::Url(_) => format!("downloaded from {}", entry.origin),
                    Origin::File(_) => format!("read from {}", entry.origin),
                };
                (entry, how)
            }
        };
        // Name and credit are rules: also of a kept source they follow the region file.
        entry.name = w.name.to_string();
        entry.attribution = w.credit.map(str::to_string);
        println!(
            "source {}: {how}, {} records, {:.1} s",
            w.name,
            entry.records,
            start.elapsed().as_secs_f64()
        );
        entries[i] = Some(entry);
    }
    if nothing_new {
        println!("nothing to download");
    }
    Ok(entries.into_iter().flatten().collect())
}

#[derive(Debug, PartialEq)]
enum Step<'a> {
    /// The data is there.
    Keep(&'a Entry),
    /// Ask the origin whether it has something newer than this.
    Ask(&'a Entry),
    /// Download it, or read the own file.
    Get,
}

/// `done` holds the sources of this run, `old` those of the last one.
fn next_step<'a>(
    w: &Wanted,
    content: Option<&str>,
    refresh: bool,
    done: &[&'a Entry],
    old: &[&'a Entry],
) -> Step<'a> {
    let address = w.origin.address_sha256();
    let find = |entries: &[&'a Entry]| entries.iter().copied().find(|e| e.is(w, &address));
    if let Some(e) = find(done) {
        return Step::Keep(e);
    }
    match find(old) {
        None => Step::Get,
        Some(e) if e.content_sha256.as_deref() != content => Step::Get,
        Some(e) if !refresh || content.is_some() => Step::Keep(e),
        Some(e) if e.etag.is_some() || e.last_modified.is_some() => Step::Ask(e),
        // The origin does not say how old its file is.
        Some(_) => Step::Get,
    }
}

/// Puts one source into a new folder and reads it once as the build does, so
/// a damaged source never gets into the manifest. `None`: the origin has
/// nothing newer than `known`.
fn prepare(
    db: &Database,
    region: &Region,
    w: &Wanted,
    content: Option<&str>,
    known: Option<&Entry>,
) -> Result<Option<Entry>> {
    let (folder, path) = db.new_folder(w.name)?;
    let mut entry = Entry {
        kind: w.kind.to_string(),
        folder,
        origin: w.origin.shown(),
        address_sha256: w.origin.address_sha256(),
        content_sha256: content.map(str::to_string),
        prepared_at: now_rfc3339(),
        ..Entry::default()
    };
    let input = match w.origin {
        Origin::File(file) => {
            let changed = fs::metadata(file).and_then(|m| m.modified());
            entry.data_date = changed.ok().map(rfc3339);
            file.clone()
        }
        Origin::Url(url) => {
            // prep.sh names its files after this one.
            let to = path.join(match w.data {
                Data::Osm => format!("{}.osm.pbf", w.name),
                _ => "download".to_string(),
            });
            eprintln!("source {}: asking {}", w.name, entry.origin);
            let Some(answer) = download(url, known, &to)? else {
                fs::remove_dir_all(&path)?;
                return Ok(None);
            };
            entry.data_date = answer.last_modified.as_deref().and_then(http_date);
            (entry.etag, entry.last_modified) = (answer.etag, answer.last_modified);
            to
        }
    };
    let mut reader = Reader::new(region, &settings(region));
    let file_name = w.origin.file_name();
    entry.records = match w.data {
        Data::Osm => {
            script(Command::new("prep.sh").args([&input, &path]).args(OSM_TAGS))?;
            if input.starts_with(&path) {
                fs::remove_file(&input)?;
            }
            entry.data_date = data_timestamp(&path)?;
            reader.osm(&path)?
        }
        Data::Gaps(source) => {
            store_records(source.format, &file_name, &input, &path)?;
            let n = reader.source(&path, source, 1)?;
            n.kept + n.skipped
        }
        Data::Landmarks(source) => {
            store_records(Format::Geojson, &file_name, &input, &path)?;
            let n = reader.landmark_source(&path, source, 1)?;
            n.kept + n.skipped
        }
    };
    ensure!(entry.records > 0, "no usable record");
    entry.bytes = db.bytes(&entry.folder);
    Ok(Some(entry))
}

struct Answer {
    etag: Option<String>,
    last_modified: Option<String>,
}

/// `None`: nothing newer than `known`. The address goes through the
/// environment, and neither the script nor curl prints it.
fn download(url: &str, known: Option<&Entry>, to: &Path) -> Result<Option<Answer>> {
    let mut fetch = Command::new("fetch.sh");
    fetch.arg("get").arg(to).env("URL", url);
    for key in ["ETAG", "LAST_MODIFIED"] {
        fetch.env_remove(key);
    }
    // The ETag never misses a change, so it goes before the date.
    match known.map(|e| (&e.etag, &e.last_modified)) {
        Some((Some(etag), _)) => _ = fetch.env("ETAG", etag),
        Some((None, Some(date))) => _ = fetch.env("LAST_MODIFIED", date),
        _ => {}
    }
    let answer = script(&mut fetch)?;
    let value = |key: &str| {
        // After a retry the answer holds the lines of every try: the last one counts.
        let text = answer.lines().rev().find_map(|l| l.strip_prefix(key))?;
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_string())
    };
    if value("code ").as_deref() == Some("304") {
        return Ok(None);
    }
    Ok(Some(Answer {
        etag: value("etag "),
        last_modified: value("last-modified "),
    }))
}

/// Writes the records of a source besides OSM as GeoJSON lines.
fn store_records(format: Format, file_name: &str, input: &Path, path: &Path) -> Result<()> {
    let places = path.join(PLACES);
    let raw = match format {
        Format::Geojson => places.clone(),
        Format::Geonames | Format::GeonamesPostal => path.join("raw"),
    };
    let own = !input.starts_with(path);
    if ARCHIVES.iter().any(|ending| file_name.ends_with(ending)) {
        script(
            Command::new("fetch.sh")
                .arg("unpack")
                .args([input, Path::new(file_name), &raw]),
        )?;
        if !own {
            fs::remove_file(input)?;
        }
    } else if own {
        fs::copy(input, &raw)?;
    } else {
        fs::rename(input, &raw)?;
    }
    if raw != places {
        let mut out = BufWriter::new(File::create(&places)?);
        extra::geonames_records(BufReader::new(File::open(&raw)?), format, &mut out)?;
        out.flush()?;
        fs::remove_file(&raw)?;
    }
    Ok(())
}

/// The time of the OSM data, from the file that prep.sh writes. Empty when the
/// extract does not say it.
fn data_timestamp(path: &Path) -> Result<Option<String>> {
    let mut date = None;
    for item in fs::read_dir(path)? {
        let file = item?.path();
        if file.extension().is_some_and(|e| e == "date") {
            let text = fs::read_to_string(&file)?;
            date = Some(text.trim().to_string()).filter(|d| !d.is_empty());
            fs::remove_file(&file)?;
        }
    }
    Ok(date)
}

/// Runs a script of this repository. Its messages go to the log.
fn script(command: &mut Command) -> Result<String> {
    let name = command.get_program().to_string_lossy().into_owned();
    let out = command
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("starting {name}: is it in PATH?"))?;
    ensure!(out.status.success(), "{name} failed ({})", out.status);
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fr_reg_4_keep_ask_or_download() {
        let region = |text: &str| {
            let osm =
                "[[osm]]\nurl = \"https://example.org/x.osm.pbf\"\n[[source]]\nname = \"a\"\n";
            Region::parse(&format!("{osm}{text}"), Path::new("/r")).unwrap()
        };
        let web = region("format = \"geonames\"\nurl = \"https://example.org/a.zip\"");
        let own = region("format = \"geonames\"\nfile = \"a.txt\"");
        let (web, own) = (&web.wanted()[1], &own.wanted()[1]);
        let entry = |w: &Wanted| Entry {
            name: "another name".into(),
            kind: w.kind.into(),
            address_sha256: w.origin.address_sha256(),
            ..Entry::default()
        };
        let plain = entry(web);
        let dated = Entry {
            last_modified: Some("Sun, 20 Dec 2026 23:50:54 GMT".into()),
            ..entry(web)
        };
        // 4.1 and 4.2: only what is not there is downloaded.
        assert_eq!(
            next_step(web, None, false, &[], &[&plain]),
            Step::Keep(&plain)
        );
        assert_eq!(next_step(web, None, false, &[], &[]), Step::Get);
        let other = Entry {
            kind: "geojson".into(),
            ..entry(web)
        };
        assert_eq!(next_step(web, None, false, &[], &[&other]), Step::Get);
        // 4.3 and 4.4: with --refresh the origin is asked, if it can tell.
        assert_eq!(
            next_step(web, None, true, &[], &[&dated]),
            Step::Ask(&dated)
        );
        assert_eq!(next_step(web, None, true, &[], &[&plain]), Step::Get);
        // The same address twice in one file: one download.
        assert_eq!(
            next_step(web, None, true, &[&dated], &[&dated]),
            Step::Keep(&dated)
        );
        // 2.3: an own file counts by its content.
        let file = Entry {
            content_sha256: Some("1".into()),
            ..entry(own)
        };
        assert_eq!(
            next_step(own, Some("1"), true, &[], &[&file]),
            Step::Keep(&file)
        );
        assert_eq!(next_step(own, Some("2"), false, &[], &[&file]), Step::Get);
    }
}
