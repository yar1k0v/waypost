//! The region file of the user: OSM extracts, name languages, the sources
//! besides OSM and the rules for landmarks. docs/region.md describes every key.
//! The settings of 0.3.1 (`PBF_URLS`, `WAYPOST_LANGS`, `SOURCES`) become the
//! same structure.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::Args;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use url::Url;

use crate::database::{file_sha256, hex};
use crate::landmarks::{self, LandmarkSource, Rules};
use crate::sources::{self, Format, Source};

const OLD_SETTINGS: [&str; 3] = ["PBF_URLS", "WAYPOST_LANGS", "SOURCES"];
const OSM_CREDIT: &str = "© OpenStreetMap contributors, ODbL 1.0";

#[derive(Args)]
pub struct RegionArgs {
    /// The region file (docs/region.md). Without it the settings of 0.3.1
    /// count: PBF_URLS, WAYPOST_LANGS and SOURCES.
    #[arg(
        long,
        env = "WAYPOST_REGION",
        value_name = "FILE",
        hide_env_values = true
    )]
    region: Option<String>,
}

/// Where the data of a source comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    /// An address for curl. It can hold a token: never print or store it.
    Url(String),
    File(PathBuf),
}

impl Origin {
    /// A relative `file` starts at `dir`.
    pub fn new(url: Option<String>, file: Option<String>, dir: &Path) -> Result<Origin> {
        match (url, file) {
            (Some(url), None) => {
                ensure!(
                    !url.is_empty() && !url.contains(char::is_whitespace),
                    "url is empty or has a space"
                );
                ensure!(
                    !url.contains(['<', '>']),
                    "url still has a placeholder such as <country>"
                );
                ensure!(
                    !url.starts_with(['/', '.']) && parse_url(&url).is_some(),
                    "url is not a web address (a file on the disk goes into `file`)"
                );
                Ok(Origin::Url(url))
            }
            (None, Some(file)) => {
                ensure!(!file.is_empty(), "file is empty");
                ensure!(
                    !file.contains("://"),
                    "file is a web address: it goes into `url`"
                );
                Ok(Origin::File(dir.join(file)))
            }
            (Some(_), Some(_)) => bail!("`url` and `file` at the same time: keep one"),
            (None, None) => bail!("`url` or `file` is missing"),
        }
    }

    /// What logs and the database say: the path of a file, of an address only
    /// the host.
    pub fn shown(&self) -> String {
        match self {
            Origin::File(path) => path.display().to_string(),
            Origin::Url(url) => match parse_url(url) {
                Some(u) => u.host_str().unwrap_or(u.path()).to_string(),
                None => String::new(),
            },
        }
    }

    /// The last part of the path, without the query.
    pub fn file_name(&self) -> String {
        let name = match self {
            Origin::File(path) => path.file_name().map(|n| n.to_string_lossy().into_owned()),
            Origin::Url(url) => {
                parse_url(url).and_then(|u| Some(u.path_segments()?.next_back()?.to_string()))
            }
        };
        name.unwrap_or_default()
    }

    /// Finds the source again in the database without storing the address.
    pub fn address_sha256(&self) -> String {
        let text = match self {
            Origin::Url(url) => url.clone(),
            Origin::File(path) => format!("file {}", path.display()),
        };
        hex(&Sha256::digest(text.as_bytes()))
    }

    /// SHA-256 of an own file, `None` for a web address.
    pub fn content_sha256(&self) -> Result<Option<String>> {
        match self {
            Origin::Url(_) => Ok(None),
            Origin::File(path) => file_sha256(path)
                .map(Some)
                .with_context(|| format!("cannot read the file {}", path.display())),
        }
    }
}

/// curl takes an address without `http://`, so we do too.
fn parse_url(url: &str) -> Option<Url> {
    Url::parse(url)
        .ok()
        .filter(|u| u.has_host() || u.scheme() == "file")
        .or_else(|| Url::parse(&format!("http://{url}")).ok())
}

/// One OSM extract.
#[derive(Debug, PartialEq)]
pub struct Extract {
    pub name: String,
    pub origin: Origin,
}

#[derive(Debug)]
pub struct Region {
    pub languages: Vec<String>,
    pub osm: Vec<Extract>,
    pub sources: Vec<Source>,
    /// `[landmarks]`. Without it the index has no landmarks.
    pub landmarks: Option<Rules>,
    pub landmark_sources: Vec<LandmarkSource>,
    /// The text the region was read from, for `settings_id`.
    settings: String,
}

/// One entry of the region file, as the database sees it.
pub struct Wanted<'a> {
    pub name: &'a str,
    /// `osm`, or the format of the source.
    pub kind: &'static str,
    pub origin: &'a Origin,
    pub credit: Option<&'a str>,
    pub data: Data<'a>,
}

/// What the entry holds, which says how to read it.
#[derive(Clone, Copy)]
pub enum Data<'a> {
    Osm,
    /// Names or postcodes for the gaps of OSM.
    Gaps(&'a Source),
    Landmarks(&'a LandmarkSource),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegionFile {
    languages: Option<Vec<String>>,
    #[serde(default)]
    osm: Vec<toml::Table>,
    #[serde(default)]
    source: Vec<toml::Table>,
    landmarks: Option<toml::Table>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OsmEntry {
    name: Option<String>,
    url: Option<String>,
    file: Option<String>,
}

impl Region {
    pub fn load(args: &RegionArgs) -> Result<Region> {
        Region::from_settings(args.region.as_deref(), |key| std::env::var(key).ok())
    }

    /// An empty text counts as not set.
    fn from_settings(region: Option<&str>, env: impl Fn(&str) -> Option<String>) -> Result<Region> {
        let set = |key: &str| env(key).filter(|v| !v.trim().is_empty());
        let Some(path) = region.filter(|r| !r.trim().is_empty()) else {
            return Region::from_old_settings(
                set("PBF_URLS"),
                set("WAYPOST_LANGS"),
                set("SOURCES"),
            );
        };
        let old: Vec<&str> = OLD_SETTINGS
            .into_iter()
            .filter(|key| set(key).is_some())
            .collect();
        ensure!(
            old.is_empty(),
            "WAYPOST_REGION is set: remove {}, the region file replaces them",
            old.join(", ")
        );
        let path = Path::new(path);
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading the region file {}", path.display()))?;
        Region::parse(&text, folder_of(path))
            .with_context(|| format!("in the region file {}", path.display()))
    }

    /// `dir` is the folder of the region file.
    pub fn parse(text: &str, dir: &Path) -> Result<Region> {
        let file = read(text)?;
        ensure!(
            !file.osm.is_empty(),
            "no [[osm]] found: a region needs at least one OSM extract"
        );
        let mut osm = Vec::new();
        for (i, table) in file.osm.into_iter().enumerate() {
            let label = label("osm extract", &table, i);
            osm.push(extract(table, dir).context(label)?);
        }
        let languages = file.languages.unwrap_or_else(|| vec!["en".into()]);
        ensure!(
            languages
                .iter()
                .all(|l| !l.is_empty() && !l.contains(char::is_whitespace)),
            "languages: an entry is empty or has a space"
        );
        let landmarks = file
            .landmarks
            .map(|t| landmarks::parse(t, languages.first()));
        let landmarks = landmarks.transpose().context("[landmarks]")?;
        let (sources, landmark_sources) = sources::parse(file.source, landmarks.as_ref(), dir)?;
        Region {
            languages,
            osm,
            sources,
            landmarks,
            landmark_sources,
            settings: text.to_string(),
        }
        .checked()
    }

    fn from_old_settings(
        urls: Option<String>,
        langs: Option<String>,
        sources: Option<String>,
    ) -> Result<Region> {
        let urls =
            urls.context("WAYPOST_REGION is not set: it names the region file (docs/region.md)")?;
        let langs = langs.unwrap_or_else(|| "en".into());
        let mut settings = format!("urls={urls} langs={langs}");
        let sources = match sources {
            None => Vec::new(),
            Some(path) => {
                let path = Path::new(&path);
                let text = std::fs::read_to_string(path)
                    .with_context(|| format!("reading the settings file {}", path.display()))?;
                settings.push_str(&text);
                old_sources(&text, folder_of(path))
                    .with_context(|| format!("in the settings file {}", path.display()))?
            }
        };
        // Nobody can set a name here, so every address gets a usable one.
        let mut names: HashSet<String> = sources.iter().map(|s| s.rule.name.clone()).collect();
        let mut osm = Vec::new();
        for (i, url) in urls.split_whitespace().enumerate() {
            let origin = Origin::new(Some(url.to_string()), None, Path::new(""))
                .with_context(|| format!("PBF_URLS, address number {}", i + 1))?;
            let base = default_name(&origin);
            let base = if usable(&base) { &base } else { "extract" };
            let (mut name, mut n) = (base.to_string(), 1);
            while !names.insert(name.clone()) {
                n += 1;
                name = format!("{base}-{n}");
            }
            osm.push(Extract { name, origin });
        }
        Region {
            languages: langs.split(',').map(str::to_string).collect(),
            osm,
            sources,
            landmarks: None,
            landmark_sources: Vec::new(),
            settings,
        }
        .checked()
    }

    /// No two entries have the same name.
    fn checked(self) -> Result<Region> {
        let sources = self.sources.iter().map(|s| s.rule.name.as_str());
        let landmarks = self.landmark_sources.iter().map(|s| s.name.as_str());
        let mut seen: HashSet<&str> = sources.chain(landmarks).collect();
        for e in &self.osm {
            ensure!(
                seen.insert(&e.name),
                "osm extract \"{}\": the name is used twice, set `name`",
                e.name
            );
        }
        Ok(self)
    }

    /// Every entry: the OSM extracts, then the sources that fill gaps, then
    /// those of landmarks, each in the order of the file.
    pub fn wanted(&self) -> Vec<Wanted<'_>> {
        let osm = self.osm.iter().map(|e| Wanted {
            name: &e.name,
            kind: "osm",
            origin: &e.origin,
            credit: Some(OSM_CREDIT),
            data: Data::Osm,
        });
        let sources = self.sources.iter().map(|s| Wanted {
            name: &s.rule.name,
            kind: s.format.as_str(),
            origin: &s.origin,
            credit: s.rule.attribution.as_deref(),
            data: Data::Gaps(s),
        });
        let landmarks = self.landmark_sources.iter().map(|s| Wanted {
            name: &s.name,
            kind: Format::Geojson.as_str(),
            origin: &s.origin,
            credit: s.attribution.as_deref(),
            data: Data::Landmarks(s),
        });
        osm.chain(sources).chain(landmarks).collect()
    }

    /// A hash of all that decides about the index: this program, the settings
    /// and the content of own files. Only the hash is stored and printed,
    /// because an address can hold a token.
    pub fn settings_id(&self) -> Result<String> {
        let program = std::env::current_exe().context("finding this program")?;
        let mut hash = Sha256::new();
        hash.update(file_sha256(&program).context("reading this program")?);
        hash.update(&self.settings);
        for w in self.wanted() {
            let content = w.origin.content_sha256().with_context(|| w.label())?;
            hash.update(content.unwrap_or_default());
        }
        Ok(hex(&hash.finalize()))
    }
}

impl Wanted<'_> {
    pub fn label(&self) -> String {
        format!("source \"{}\"", self.name)
    }
}

/// A `SOURCES` file of 0.3.1: `[[source]]` entries only.
pub fn old_sources(text: &str, dir: &Path) -> Result<Vec<Source>> {
    let file = read(text)?;
    ensure!(
        file.osm.is_empty() && file.languages.is_none(),
        "`[[osm]]` and `languages` need WAYPOST_REGION instead of SOURCES"
    );
    ensure!(
        file.landmarks.is_none() && !file.source.iter().any(landmarks::is_source),
        "landmarks need a region file: set WAYPOST_REGION instead of SOURCES"
    );
    ensure!(!file.source.is_empty(), "no [[source]] found");
    Ok(sources::parse(file.source, None, dir)?.0)
}

/// The error has the line number, never the text of the line: it can hold an
/// address with a token.
fn read(text: &str) -> Result<RegionFile> {
    toml::from_str(text).map_err(|e: toml::de::Error| {
        let at = e.span().map_or(0, |s| s.start.min(text.len()));
        let line = text.as_bytes()[..at]
            .iter()
            .filter(|b| **b == b'\n')
            .count()
            + 1;
        let text = text.lines().nth(line - 1).and_then(|l| l.split_once('='));
        let key = text.map_or("", |(key, _)| key.trim());
        anyhow!("line {line}: {}", mistake(e.message(), key))
    })
}

/// Reads one entry. An error names the key and what is expected there.
pub fn convert<T: DeserializeOwned>(table: toml::Table) -> Result<T> {
    table.try_into().map_err(|e: toml::de::Error| {
        let text = e.to_string();
        let key = text.rsplit_once("\nin `").map_or("", |(_, key)| key);
        let key = key.trim_end().trim_end_matches('`');
        anyhow!("{}", mistake(e.message(), key))
    })
}

/// The message of the parser without the wrong value, which can be an address
/// with a token. A single word stays: a misspelt key or format.
fn mistake(message: &str, key: &str) -> String {
    let word = |text: &str| {
        let ok = |c: char| c.is_ascii_alphanumeric() || "_-".contains(c);
        !text.is_empty() && text.chars().all(ok)
    };
    // Such as: invalid type: string "...", expected a sequence
    let mut out = match message.rsplit_once(", expected ") {
        None => message.to_string(),
        Some((wrong, expected)) => {
            let (what, value) = wrong.split_once([':', '`']).unwrap_or((wrong, ""));
            let (what, value) = (what.trim_end(), value.trim_end_matches('`'));
            if word(value) {
                format!("{what} `{value}`, expected {expected}")
            } else {
                format!("{what}, expected {expected}")
            }
        }
    };
    if key.split('.').all(word) {
        out.push_str(&format!(" (key `{key}`)"));
    }
    out
}

/// Names an entry in an error: by its name, or by its position.
pub fn label(what: &str, table: &toml::Table, i: usize) -> String {
    match table.get("name").and_then(toml::Value::as_str) {
        // An address in the wrong place is not a name.
        Some(name) if !name.contains([':', '/', '?', '@']) => format!("{what} \"{name}\""),
        _ => format!("{what} number {}", i + 1),
    }
}

fn extract(table: toml::Table, dir: &Path) -> Result<Extract> {
    let e: OsmEntry = convert(table)?;
    let origin = Origin::new(e.url, e.file, dir)?;
    let name = e.name.unwrap_or_else(|| default_name(&origin));
    ensure!(
        usable(&name),
        "no usable name: set `name` without spaces, slashes and colons"
    );
    Ok(Extract { name, origin })
}

fn default_name(origin: &Origin) -> String {
    let file = origin.file_name();
    file.strip_suffix(".osm.pbf").unwrap_or(&file).to_string()
}

/// The name of an extract is the first part of a folder name.
fn usable(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(|c: char| c.is_whitespace() || "/\\:".contains(c))
}

fn folder_of(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new(""))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OSM: &str = "[[osm]]\nurl = \"https://example.org/a/testland-latest.osm.pbf\"\n";
    const SOURCE: &str = "[[source]]\nname = \"places\"\nformat = \"geonames\"\nurl = \"https://example.org/p.zip\"\n";

    fn parse(text: &str) -> Result<Region> {
        Region::parse(text, Path::new("/region"))
    }

    fn error(text: &str) -> String {
        format!("{:#}", parse(text).unwrap_err())
    }

    #[test]
    fn a_region_file_is_read() {
        let r = parse(&format!(
            "languages = [\"en\", \"de\"]\n{OSM}[[osm]]\nname = \"mine\"\nfile = \"x.osm.pbf\"\n{SOURCE}"
        ))
        .unwrap();
        assert_eq!(r.languages, ["en", "de"]);
        let names: Vec<&str> = r.wanted().iter().map(|w| w.name).collect();
        assert_eq!(names, ["testland-latest", "mine", "places"]);
        let file = Path::new("/region").join("x.osm.pbf");
        assert_eq!(r.osm[1].origin, Origin::File(file));
        assert_eq!(parse(OSM).unwrap().languages, ["en"]);
    }

    #[test]
    fn fr_reg_1_3_mistakes_name_the_entry() {
        for (text, parts) in [
            (format!("{OSM}key = 1"), ["osm extract number 1", "key"]),
            (
                format!("{OSM}name = \"a b\""),
                ["osm extract \"a b\"", "name"],
            ),
            (
                format!("{OSM}file = \"x\""),
                ["osm extract number 1", "keep one"],
            ),
            (
                format!("{OSM}{SOURCE}max_distance_km = 0"),
                ["source \"places\"", "max_distance_km"],
            ),
            (format!("{OSM}{OSM}"), ["\"testland-latest\"", "twice"]),
            (
                format!("{OSM}name = \"places\"\n{SOURCE}"),
                ["\"places\"", "twice"],
            ),
            (format!("{OSM}[landmark]\n"), ["line 3", "landmark"]),
            (format!("language = 1\n{OSM}"), ["line 1", "language"]),
        ] {
            let e = error(&text);
            assert!(parts.iter().all(|p| e.contains(p)), "{text}\n{e}");
        }
        let placeholder = OSM.replace("testland", "<country>");
        assert!(error(&placeholder).contains("placeholder"));
        let path = OSM.replace("https://example.org", "");
        assert!(error(&path).contains("`file`"));
    }

    #[test]
    fn an_error_never_repeats_an_address() {
        for text in [
            "osm = \"https://u:secret@example.org/x\"",
            "[[osm]]\nurl = \"https://u:secret@example.org/x",
            "[[osm]]\nurl = [\"https://u:secret@example.org/x\"]",
            "[[osm]]\nurl = \"https://example.org/?key=secret\"",
        ] {
            let e = error(text);
            assert!(!e.contains("secret"), "{e}");
        }
        let url = |u: &str| Origin::new(Some(u.into()), None, Path::new("")).unwrap();
        let o = url("https://u:secret@example.org:8443/secret/x.osm.pbf?key=secret");
        assert_eq!(o.shown(), "example.org");
        assert_eq!(o.file_name(), "x.osm.pbf");
        assert_eq!(url("file:///data/x.osm.pbf").shown(), "/data/x.osm.pbf");
    }

    #[test]
    fn fr_reg_1_4_an_osm_extract_is_needed() {
        assert!(error(SOURCE).contains("at least one OSM extract"));
        assert!(error("").contains("at least one OSM extract"));
    }

    #[test]
    fn fr_reg_8_2_old_settings_beside_a_region_file_are_named() {
        let env = |key: &str| match key {
            "PBF_URLS" => Some("https://example.org/x.osm.pbf".to_string()),
            "SOURCES" => Some("/s.toml".to_string()),
            _ => Some(String::new()),
        };
        let e = Region::from_settings(Some("/region.toml"), env).unwrap_err();
        let e = e.to_string();
        assert!(
            e.contains("PBF_URLS, SOURCES") && !e.contains("LANGS"),
            "{e}"
        );
    }

    #[test]
    fn old_settings_give_the_same_region() {
        let env = |key: &str| {
            let v = match key {
                "PBF_URLS" => {
                    "https://example.org/a/testland-latest.osm.pbf  https://example.org/b.osm.pbf?key=1"
                }
                "WAYPOST_LANGS" => "en,de",
                _ => return None,
            };
            Some(v.to_string())
        };
        let old = Region::from_settings(None, env).unwrap();
        let new = parse(&format!(
            "languages = [\"en\", \"de\"]\n{OSM}[[osm]]\nurl = \"https://example.org/b.osm.pbf?key=1\""
        ))
        .unwrap();
        assert_eq!((&old.languages, &old.osm), (&new.languages, &new.osm));
        assert_eq!(old.osm[1].name, "b");
        let e = Region::from_settings(Some(" "), |_| None).unwrap_err();
        assert!(e.to_string().contains("WAYPOST_REGION"), "{e}");
    }
}
