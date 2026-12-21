//! Landmarks: named objects such as a fuel station or a hospital, which an
//! answer can name beside the address. `[landmarks]` of the region file has all
//! the rules (docs/region.md), and all of them work at build.

use std::collections::HashMap;
use std::io::BufRead;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use regex::{Regex, RegexBuilder, RegexSet, RegexSetBuilder};
use serde::Deserialize;
use serde_json::Value;
use waypost_core::format::{
    BuildSettings, IndexWriter, LANDMARK_MAX_CLASSES, LANDMARK_MAX_DISTANCE_M, LandmarkClass,
    LandmarkCredit, LandmarkMeta,
};
use waypost_core::geo::{LocalFrame, Point};
use waypost_core::model::{GENERAL_NAME, GridBuilder, GridSpec, Landmark, OSM, sec};

use crate::areas::{parse_geometry, ring_km2};
use crate::extra::{Counts, clean, point, text, without_notes};
use crate::region::{Origin, convert, label};
use crate::sources::{Format, check_name};
use crate::streets::centroid;
use crate::{Tables, open};

/// The objects that the region database holds for landmarks: those with one of
/// these tags, and a name or a brand. A key alone stands for all its values.
/// prep.sh gets this list. Another list needs a new `database::FORMAT`.
pub const OSM_TAGS: [&str; 20] = [
    "aeroway",
    "amenity",
    "barrier=border_control,toll_booth",
    "building",
    "craft",
    "emergency",
    "healthcare",
    "highway=bus_stop,rest_area,services,toll_gantry",
    "historic",
    "industrial",
    "landuse=commercial,industrial,military,port,quarry,religious,retail",
    "leisure",
    "man_made",
    "military",
    "natural=peak",
    "office",
    "public_transport",
    "railway=halt,station,subway_entrance,tram_stop",
    "shop",
    "tourism",
];

/// A record of a source goes when OSM or an earlier source has the same class
/// this near, or the same class and name within the second distance.
const SAME_CLASS_M: f64 = 300.0;
const SAME_NAME_M: f64 = 2_000.0;

/// `[landmarks]` as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Section {
    #[serde(default)]
    skip_names: Vec<String>,
    #[serde(default)]
    rename: Vec<Rename>,
    #[serde(default)]
    class: Vec<toml::Table>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    find: String,
    to: String,
}

/// One `[[landmarks.class]]` as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClassEntry {
    name: String,
    #[serde(default)]
    osm: Vec<String>,
    osm_name: Option<Vec<String>>,
    when_name: Option<String>,
    max_distance_km: f64,
    generic: Option<String>,
    add_word: Option<AddWord>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddWord {
    word: String,
    unless: String,
}

/// A `[[source]]` with `fills = "landmark"` as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceEntry {
    name: String,
    format: Format,
    url: Option<String>,
    file: Option<String>,
    fills: String,
    attribution: Option<String>,
    fields: NameFields,
    classes: Vec<ClassMatch>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NameFields {
    name: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClassMatch {
    class: String,
    #[serde(rename = "match")]
    pattern: String,
}

/// The checked rules of `[landmarks]`.
#[derive(Debug)]
pub struct Rules {
    skip_names: RegexSet,
    rename: Vec<(Regex, String)>,
    classes: Vec<Class>,
}

#[derive(Debug)]
struct Class {
    name: String,
    /// Key and value. One of them is enough.
    osm: Vec<(String, String)>,
    /// The first of these tags with a usable name counts.
    osm_name: Vec<String>,
    when_name: Option<Regex>,
    max_distance_m: f64,
    generic: Option<Regex>,
    /// A word for the end of the name, and the names that do not need it.
    add_word: Option<(String, Regex)>,
}

/// One checked source of landmarks.
#[derive(Debug)]
pub struct LandmarkSource {
    pub name: String,
    pub origin: Origin,
    pub attribution: Option<String>,
    name_fields: Vec<String>,
    /// The first pattern that fits the name gives the class.
    classes: Vec<(Regex, String)>,
}

/// Upper and lower case are the same, as in every pattern of the region file.
fn pattern(key: &str, text: &str) -> Result<Regex> {
    let regex = RegexBuilder::new(text).case_insensitive(true).build();
    regex.with_context(|| key.to_string())
}

/// Checks `[landmarks]`. `language` is the first one of the region.
pub fn parse(table: toml::Table, language: Option<&String>) -> Result<Rules> {
    let section: Section = convert(table)?;
    ensure!(!section.class.is_empty(), "no [[landmarks.class]] found");
    ensure!(
        section.class.len() <= LANDMARK_MAX_CLASSES,
        "more than {LANDMARK_MAX_CLASSES} classes"
    );
    let mut classes = Vec::new();
    for (i, table) in section.class.into_iter().enumerate() {
        let label = label("class", &table, i);
        let class = convert(table).and_then(|e| check(e, language));
        classes.push(class.context(label)?);
    }
    let rename = section.rename.into_iter();
    Ok(Rules {
        skip_names: RegexSetBuilder::new(&section.skip_names)
            .case_insensitive(true)
            .build()
            .context("skip_names")?,
        rename: rename
            .map(|r| Ok((pattern("rename", &r.find)?, r.to)))
            .collect::<Result<_>>()?,
        classes,
    })
}

fn check(e: ClassEntry, language: Option<&String>) -> Result<Class> {
    ensure!(
        !e.name.is_empty() && e.name.trim() == e.name && !e.name.contains(',') && e.name != "all",
        "the name must not be empty or \"all\", have a comma, or start or end with a space: \
         the parameter `landmark` of a request uses it"
    );
    let max_distance_m = e.max_distance_km * 1000.0;
    ensure!(
        max_distance_m > 0.0 && max_distance_m <= LANDMARK_MAX_DISTANCE_M,
        "max_distance_km must be over 0 and at most {}",
        LANDMARK_MAX_DISTANCE_M / 1000.0
    );
    let mut osm = Vec::new();
    for tag in &e.osm {
        let Some((key, value)) = tag.split_once('=') else {
            bail!("osm: \"{tag}\" is not key=value");
        };
        ensure!(
            is_held(key, value),
            "osm: the region database does not hold {tag}. It holds: {}",
            OSM_TAGS.join("; ")
        );
        osm.push((key.to_string(), value.to_string()));
    }
    let mut osm_name = Vec::new();
    for key in e.osm_name.unwrap_or_else(|| vec!["name".into()]) {
        ensure!(
            key == "name" || key == "brand" || key.starts_with("name:"),
            "osm_name: the region database holds objects by their name and brand, not by {key}. \
             Use name, name:<language> or brand"
        );
        osm_name.extend(language.map(|l| format!("{key}:{l}")));
        osm_name.push(key);
    }
    let optional = |key: &str, text: Option<String>| text.map(|t| pattern(key, &t)).transpose();
    let add_word = e.add_word;
    Ok(Class {
        name: e.name,
        osm,
        osm_name,
        when_name: optional("when_name", e.when_name)?,
        max_distance_m,
        generic: optional("generic", e.generic)?,
        add_word: add_word
            .map(|a| Ok::<_, anyhow::Error>((a.word, pattern("add_word", &a.unless)?)))
            .transpose()?,
    })
}

fn is_held(key: &str, value: &str) -> bool {
    OSM_TAGS.iter().any(|held| match held.split_once('=') {
        None => *held == key,
        Some((k, values)) => k == key && values.split(',').any(|v| v == value),
    })
}

/// Whether a `[[source]]` goes to `source` below. A misspelt value too: the
/// error there names the right one.
pub fn is_source(table: &toml::Table) -> bool {
    let fills = table.get("fills").and_then(toml::Value::as_str);
    fills.is_some_and(|f| f.starts_with("landmark"))
}

/// Checks a `[[source]]` of landmarks. A relative `file` starts at `dir`.
pub fn source(table: toml::Table, rules: Option<&Rules>, dir: &Path) -> Result<LandmarkSource> {
    let e: SourceEntry = convert(table)?;
    ensure!(e.fills == "landmark", "fills must be \"landmark\"");
    let rules = rules.context("fills = \"landmark\" needs the section [landmarks]")?;
    check_name(&e.name)?;
    ensure!(
        e.format == Format::Geojson,
        "landmarks need the format \"geojson\""
    );
    ensure!(!e.fields.name.is_empty(), "fields.name is empty");
    ensure!(!e.classes.is_empty(), "classes is empty");
    let mut classes = Vec::new();
    for c in e.classes {
        ensure!(
            rules.classes.iter().any(|known| known.name == c.class),
            "classes: no [[landmarks.class]] has the name \"{}\"",
            c.class
        );
        classes.push((pattern("classes", &c.pattern)?, c.class));
    }
    Ok(LandmarkSource {
        origin: Origin::new(e.url, e.file, dir)?,
        name: e.name,
        attribution: e.attribution,
        name_fields: e.fields.name,
        classes,
    })
}

impl Rules {
    /// The part that the index stores.
    pub fn meta(&self, sources: &[LandmarkSource]) -> LandmarkMeta {
        let class = |c: &Class| LandmarkClass {
            name: c.name.clone(),
            max_distance_m: c.max_distance_m,
        };
        let credit = |s: &LandmarkSource| LandmarkCredit {
            name: s.name.clone(),
            attribution: s.attribution.clone(),
        };
        LandmarkMeta {
            classes: self.classes.iter().map(class).collect(),
            sources: sources.iter().map(credit).collect(),
        }
    }

    /// The first usable name of `keys`, cleaned and renamed. `None` when there
    /// is none or `skip_names` leaves it out.
    fn name(&self, properties: &Value, keys: &[String]) -> Option<String> {
        let mut name = keys.iter().find_map(|k| {
            let raw = text(&properties[k])?;
            let raw = without_notes(&raw);
            let one_case = raw.to_lowercase() == raw || raw.to_uppercase() == raw;
            let name = clean(raw)?;
            Some(if one_case { capitals(&name) } else { name })
        })?;
        for (find, to) in &self.rename {
            if find.is_match(&name) {
                name = find.replace_all(&name, to.as_str()).into_owned();
            }
        }
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        (!name.is_empty() && !self.skip_names.is_match(&name)).then_some(name)
    }

    /// Position, name and class of an OSM object. The first class that fits counts.
    fn osm_landmark(&self, f: &Value) -> Option<Found> {
        let p = &f["properties"];
        let (class, name) = self.classes.iter().enumerate().find_map(|(i, c)| {
            if !c.osm.iter().any(|(key, value)| p[key] == *value) {
                return None;
            }
            let name = self.name(p, &c.osm_name)?;
            c.takes(&name).then_some((i, name))
        })?;
        let g = &f["geometry"];
        let largest = |rings: Vec<Vec<Point>>| {
            let ring = rings
                .into_iter()
                .max_by(|a, b| ring_km2(a).total_cmp(&ring_km2(b)));
            ring.map(|r| centroid(&r))
        };
        let pt = position(g).or_else(|| largest(parse_geometry(g)?.0))?;
        Some(self.found(pt, name, class, OSM))
    }

    /// The same for a record of another source: points only.
    fn source_landmark(&self, f: &Value, source: &LandmarkSource, dataset: u8) -> Option<Found> {
        let name = self.name(&f["properties"], &source.name_fields)?;
        let (_, class) = source.classes.iter().find(|(p, _)| p.is_match(&name))?;
        let fits = |c: &Class| c.name == *class && c.takes(&name);
        let class = self.classes.iter().position(fits)?;
        Some(self.found(position(&f["geometry"])?, name, class, dataset))
    }

    fn found(&self, pt: Point, mut name: String, class: usize, dataset: u8) -> Found {
        let c = &self.classes[class];
        let general = c.generic.as_ref().is_some_and(|p| p.is_match(&name));
        if let Some((word, unless)) = &c.add_word
            && !unless.is_match(&name)
        {
            name = format!("{name} {word}");
        }
        Found {
            pt,
            name,
            class,
            dataset,
            general,
        }
    }
}

impl Class {
    fn takes(&self, name: &str) -> bool {
        self.when_name.as_ref().is_none_or(|p| p.is_match(name))
    }
}

fn position(g: &Value) -> Option<Point> {
    let c = &g["coordinates"];
    (g["type"] == "Point")
        .then(|| point(c[1].as_f64(), c[0].as_f64()))
        .flatten()
}

/// Each word with a capital: "St Mary's Clinic". Only Latin, Greek, Cyrillic
/// and Armenian letters change: Georgian, for one, has no capitals in names.
fn capitals(name: &str) -> String {
    let titled = |c: char| (c as u32) < 0x590 || (0x1E00..0x2000).contains(&(c as u32));
    let mut out = String::with_capacity(name.len());
    let mut start = true;
    for c in name.chars() {
        match (titled(c), start) {
            (false, _) => out.push(c),
            (true, true) => out.extend(c.to_uppercase()),
            (true, false) => out.extend(c.to_lowercase()),
        }
        start = !c.is_alphanumeric() && !"'’".contains(c);
    }
    out
}

/// A landmark for the index.
#[derive(Debug, PartialEq)]
struct Found {
    pt: Point,
    name: String,
    /// Position in `Rules::classes`.
    class: usize,
    dataset: u8,
    general: bool,
}

/// Collects the landmarks of all sources and writes their sections.
pub struct Landmarks<'a> {
    rules: &'a Rules,
    grid: GridSpec,
    found: Vec<Found>,
    /// Positions in `found` per grid cell.
    cells: HashMap<u64, Vec<usize>>,
    duplicates: u64,
}

impl<'a> Landmarks<'a> {
    pub fn new(rules: &'a Rules, s: &BuildSettings) -> Landmarks<'a> {
        Landmarks {
            rules,
            grid: GridSpec { size: s.admin_cell },
            found: Vec::new(),
            cells: HashMap::new(),
            duplicates: 0,
        }
    }

    pub fn summary(&self) -> String {
        let mut out = format!("{} landmarks", self.found.len());
        for (i, c) in self.rules.classes.iter().enumerate() {
            let n = self.found.iter().filter(|l| l.class == i).count();
            out.push_str(&format!(", {} {n}", c.name));
        }
        out.push_str(&format!("; {} duplicates left out", self.duplicates));
        out
    }

    /// Reads the landmark file of an OSM extract. OSM comes before the sources.
    pub fn read_osm(&mut self, path: &Path) -> Result<()> {
        for (i, line) in open(path)?.lines().enumerate() {
            let line = line?;
            let line = line.trim_start_matches('\u{1e}').trim();
            if line.is_empty() {
                continue;
            }
            let f: Value = serde_json::from_str(line)
                .with_context(|| format!("{}:{}", path.display(), i + 1))?;
            if let Some(l) = self.rules.osm_landmark(&f) {
                self.add(l);
            }
        }
        Ok(())
    }

    /// Reads another source. `dataset` is its number, from 1. Fails when no
    /// record is usable, as `extra::read` does.
    pub fn read_source(
        &mut self,
        input: impl BufRead,
        source: &LandmarkSource,
        dataset: u8,
    ) -> Result<Counts> {
        let mut n = Counts::default();
        for (i, line) in input.lines().enumerate() {
            let line = line.with_context(|| format!("line {}", i + 1))?;
            if line.trim().is_empty() {
                continue;
            }
            let f = serde_json::from_str(&line).with_context(|| format!("line {}", i + 1))?;
            match self.rules.source_landmark(&f, source, dataset) {
                None => n.skipped += 1,
                Some(l) => {
                    n.kept += 1;
                    if self.is_known(&l) {
                        self.duplicates += 1;
                    } else {
                        self.add(l);
                    }
                }
            }
        }
        ensure!(n.kept > 0, "no usable record, {} skipped", n.skipped);
        Ok(n)
    }

    fn add(&mut self, l: Found) {
        let cell = self.cells.entry(self.grid.key_of(l.pt)).or_default();
        cell.push(self.found.len());
        self.found.push(l);
    }

    /// Whether OSM or an earlier source has this landmark. Two sides of the
    /// 180th meridian are not compared.
    fn is_known(&self, l: &Found) -> bool {
        let f = LocalFrame::new(l.pt);
        let (sw, ne) = (
            f.point_at(-SAME_NAME_M, -SAME_NAME_M),
            f.point_at(SAME_NAME_M, SAME_NAME_M),
        );
        let class = |l: &Found| &self.rules.classes[l.class].name;
        self.grid
            .cells_in_box(sw, ne)
            .filter_map(|(row, col)| self.cells.get(&GridSpec::key(row, col)))
            .flatten()
            .map(|&i| &self.found[i])
            .filter(|other| other.dataset < l.dataset && class(other) == class(l))
            .any(|other| {
                let d = f.dist(other.pt);
                d <= SAME_CLASS_M
                    || (d <= SAME_NAME_M && other.name.to_lowercase() == l.name.to_lowercase())
            })
    }

    pub fn write(&self, w: &mut IndexWriter, t: &mut Tables) -> Result<()> {
        let mut g = GridBuilder::default();
        let mut records = Vec::with_capacity(self.found.len());
        for (i, l) in self.found.iter().enumerate() {
            g.insert(self.grid.key_of(l.pt), i as u32);
            let name = t.strings.add(&l.name);
            records.push(Landmark {
                pt: l.pt,
                name: t.names.add(name, &[]),
                class: l.class as u8,
                dataset: l.dataset,
                flags: if l.general { GENERAL_NAME } else { 0 },
                _pad: 0,
            });
        }
        let (cells, ids) = g.finish();
        w.add(sec::LANDMARKS, &records)?;
        w.add(sec::LANDMARK_GRID, &cells)?;
        w.add(sec::LANDMARK_IDS, &ids)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::settings;
    use crate::region::Region;
    use serde_json::json;

    const OSM_EXTRACT: &str = "[[osm]]\nurl = \"https://example.org/x.osm.pbf\"\n";
    const RULES: &str = r#"
[landmarks]
skip_names = ['^dr\b']
rename = [{ find = '^acme( fuel)?$', to = 'Acme petrol pump' }]
[[landmarks.class]]
name = "hospital"
osm = ["amenity=hospital"]
when_name = '\b(district|general)\b'
max_distance_km = 1
[[landmarks.class]]
name = "hospital"
osm = ["amenity=hospital", "amenity=clinic"]
max_distance_km = 0.5
generic = '^(hospital|clinic)$'
add_word = { word = "hospital", unless = 'hospital|clinic' }
[[landmarks.class]]
name = "fuel"
osm = ["amenity=fuel"]
osm_name = ["brand", "name"]
max_distance_km = 0.5
"#;
    const SOURCE: &str = r#"
[[source]]
name = "facilities"
format = "geojson"
fills = "landmark"
url = "https://example.org/facilities.geojsonl"
fields = { name = ["title"] }
classes = [{ class = "hospital", match = 'hospital|clinic|care' }, { class = "fuel", match = 'fuel' }]
"#;

    fn parse(text: &str) -> Result<Region> {
        Region::parse(&format!("{OSM_EXTRACT}{text}"), Path::new(""))
    }

    fn region() -> Region {
        parse(&format!("{RULES}{SOURCE}")).unwrap()
    }

    /// A feature `north_m` metres north of a fixed point.
    fn feature(properties: Value, north_m: f64) -> Value {
        let origin = Point::from_deg(10.0, 20.0).unwrap();
        let p = LocalFrame::new(origin).point_at(0.0, north_m);
        json!({
            "properties": properties,
            "geometry": { "type": "Point", "coordinates": [p.lon_deg(), p.lat_deg()] },
        })
    }

    #[test]
    fn wp_25_4_names_and_classes_follow_the_rules() {
        let region = region();
        let rules = region.landmarks.as_ref().unwrap();
        let of = |properties: Value| {
            let l = rules.osm_landmark(&feature(properties, 0.0))?;
            Some((l.name, l.class, l.general))
        };
        let is = |name: &str, class, general| Some((name.to_string(), class, general));
        let hospital = |name: &str| of(json!({ "amenity": "hospital", "name": name }));
        // The first class that fits: the one with the longer distance.
        assert_eq!(
            hospital("TESTVILLE GENERAL HOSPITAL"),
            is("Testville General Hospital", 0, false)
        );
        assert_eq!(hospital("Kandru"), is("Kandru hospital", 1, false));
        assert_eq!(hospital("hospital"), is("Hospital", 1, true));
        for name in [
            "ST MARY'S CLINIC",
            "ST MARY'S CLINIC (Part)",
            "st mary's clinic",
            "St Mary's Clinic (Part)",
        ] {
            assert_eq!(hospital(name), is("St Mary's Clinic", 1, false));
        }
        // Capitals only where a script has them in names.
        for (name, to) in [
            ("ЦЕНТРАЛЬНАЯ БОЛЬНИЦА", "Центральная Больница"),
            ("центральная больница", "Центральная Больница"),
            ("Центральная больница", "Центральная больница"),
            ("ცენტრალური საავადმყოფო", "ცენტრალური საავადმყოფო"),
            ("केंद्रीय अस्पताल", "केंद्रीय अस्पताल"),
        ] {
            assert_eq!(hospital(name), is(&format!("{to} hospital"), 1, false));
        }
        assert_eq!(hospital("Dr Example Hospital"), None);
        assert_eq!(
            of(json!({ "amenity": "clinic", "name": "Klinik", "name:en": "Clinic" })),
            is("Clinic", 1, true)
        );
        assert_eq!(
            of(json!({ "amenity": "fuel", "name": "Roadside", "brand": "ACME" })),
            is("Acme petrol pump", 2, false)
        );
        assert_eq!(
            of(json!({ "amenity": "fuel", "name": "roadside stop" })),
            is("Roadside Stop", 2, false)
        );
        assert_eq!(of(json!({ "amenity": "fuel" })), None);
        assert_eq!(of(json!({ "amenity": "bank", "name": "Bank" })), None);

        // A source has the same rules, and its own patterns for the class.
        let source = &region.landmark_sources[0];
        let of = |title: &str| {
            let l = rules.source_landmark(&feature(json!({ "title": title }), 0.0), source, 1)?;
            Some((l.name, l.class, l.general))
        };
        assert_eq!(of("DISTRICT CARE"), is("District Care", 0, false));
        assert_eq!(of("Kandru care"), is("Kandru care hospital", 1, false));
        assert_eq!(of("Dr Example Clinic"), None);
        assert_eq!(of("Village school"), None);
    }

    #[test]
    fn an_outline_counts_with_its_centre() {
        let region = region();
        let rules = region.landmarks.as_ref().unwrap();
        let ring = json!([
            [20.0, 10.0],
            [20.2, 10.0],
            [20.2, 10.1],
            [20.0, 10.1],
            [20.0, 10.0]
        ]);
        let f = json!({
            "properties": { "amenity": "hospital", "name": "Kandru", "title": "Kandru hospital" },
            "geometry": { "type": "Polygon", "coordinates": [ring] },
        });
        let l = rules.osm_landmark(&f).unwrap();
        let centre = Point::from_deg(10.05, 20.1).unwrap();
        assert!(LocalFrame::new(centre).dist(l.pt) < 20.0, "{:?}", l.pt);
        // A source has points only.
        assert_eq!(
            rules.source_landmark(&f, &region.landmark_sources[0], 1),
            None
        );
        // Of several outlines the largest counts.
        let small = json!([[[20.0, 10.0], [20.01, 10.0], [20.01, 10.01], [20.0, 10.0]]]);
        let f = json!({
            "properties": f["properties"],
            "geometry": { "type": "MultiPolygon", "coordinates": [small, [ring]] },
        });
        let l = rules.osm_landmark(&f).unwrap();
        assert!(LocalFrame::new(centre).dist(l.pt) < 20.0, "{:?}", l.pt);
    }

    #[test]
    fn wp_25_4_mistakes_name_the_entry() {
        let hospital = "class \"hospital\"";
        let fuel = "class \"fuel\"";
        let section = "[landmarks]";
        let source = "source \"facilities\"";
        let km = "max_distance_km = 1\n";
        let tag = "\"amenity=fuel\"";
        let name = "name = \"fuel\"";
        for (from, to, parts) in [
            ("osm_name", "osm_names", [fuel, "osm_names"]),
            (
                "[\"brand\", \"name\"]",
                "[\"operator\"]",
                [fuel, "not by operator"],
            ),
            ("skip_names", "skip", [section, "skip"]),
            (km, "", [hospital, "max_distance_km"]),
            (km, "max_distance_km = 0\n", [hospital, "over 0"]),
            (km, "max_distance_km = 1.1\n", [hospital, "at most 1"]),
            (
                "'^(hospital|clinic)$'",
                "'^(hospital'",
                [hospital, "generic"],
            ),
            ("'^dr\\b'", "'^(dr'", [section, "skip_names"]),
            ("'^acme( fuel)?$'", "'^acme('", [section, "rename"]),
            (tag, "\"amenity\"", [fuel, "key=value"]),
            // Tags that the region database leaves out.
            (
                tag,
                "\"surface=paved\"",
                ["does not hold surface=paved", "amenity"],
            ),
            (
                tag,
                "\"highway=primary\"",
                ["does not hold highway=primary", "bus_stop"],
            ),
            // Names that a request cannot ask for.
            (name, "name = \"all\"", ["class \"all\"", "must not be"]),
            (name, "name = \"fuel,gas\"", ["class \"fuel,gas\"", "comma"]),
            (name, "name = \"\"", ["class", "empty"]),
            // The source.
            ("class = \"fuel\"", "class = \"bank\"", [source, "\"bank\""]),
            ("match = 'fuel'", "match = '(fuel'", [source, "classes"]),
            (
                "fields = ",
                "use_when = [\"no_place\"]\nfields = ",
                [source, "use_when"],
            ),
            (
                "fields = ",
                "max_distance_km = 2\nfields = ",
                [source, "max_distance_km"],
            ),
            ("\"geojson\"", "\"geonames\"", [source, "geojson"]),
            (
                "\"landmark\"",
                "\"landmarks\"",
                [source, "fills must be \"landmark\""],
            ),
        ] {
            let text = format!("{RULES}{SOURCE}");
            assert!(text.contains(from), "{from}");
            let e = format!("{:#}", parse(&text.replace(from, to)).unwrap_err());
            assert!(parts.iter().all(|p| e.contains(p)), "{to}: {e}");
        }
        let error = |text: &str| format!("{:#}", parse(text).unwrap_err());
        assert!(error("[landmarks]\n").contains("[[landmarks.class]]"));
        assert!(error(SOURCE).contains("needs the section [landmarks]"));
        assert!(error(&format!("{RULES}{SOURCE}{SOURCE}")).contains("used twice"));
        let class = "[[landmarks.class]]\nname = \"a\"\nmax_distance_km = 1\n";
        assert!(parse(&class.repeat(64)).is_ok());
        assert!(error(&class.repeat(65)).contains("more than 64"));
        // The settings of 0.3.1.
        for text in [format!("{RULES}{SOURCE}"), SOURCE.to_string()] {
            let e = crate::region::old_sources(&text, Path::new("")).unwrap_err();
            assert!(e.to_string().contains("region file"), "{e}");
        }
    }

    #[test]
    fn wp_25_6_a_known_landmark_goes() {
        let region = region();
        let rules = region.landmarks.as_ref().unwrap();
        let source = &region.landmark_sources[0];
        let line = |title: &str, m: f64| feature(json!({ "title": title }), m).to_string();
        // Beside "Kandru clinic" of OSM.
        let stays = |title: &str, m: f64| {
            let mut l = Landmarks::new(rules, &settings(&region));
            let osm = json!({ "amenity": "clinic", "name": "Kandru clinic" });
            l.add(rules.osm_landmark(&feature(osm, 0.0)).unwrap());
            let n = l.read_source(line(title, m).as_bytes(), source, 1).unwrap();
            assert_eq!(n.kept, 1);
            l.found.len() == 2
        };
        assert!(!stays("Other clinic", 299.0));
        assert!(stays("Other clinic", 301.0));
        assert!(!stays("KANDRU CLINIC", 1_900.0));
        assert!(stays("KANDRU CLINIC", 2_100.0));
        // The same class with another distance, and another class.
        assert!(!stays("General hospital", 299.0));
        assert!(stays("Kandru fuel", 10.0));

        // An earlier source counts as OSM does, the same source does not.
        let mut l = Landmarks::new(rules, &settings(&region));
        let two = format!("{}\n{}\n", line("A clinic", 0.0), line("B clinic", 100.0));
        l.read_source(two.as_bytes(), source, 1).unwrap();
        assert_eq!((l.found.len(), l.duplicates), (2, 0));
        l.read_source(two.as_bytes(), source, 2).unwrap();
        assert_eq!((l.found.len(), l.duplicates), (2, 2));
    }

    #[test]
    fn wp_25_7_a_source_without_a_usable_record_fails() {
        let region = region();
        let rules = region.landmarks.as_ref().unwrap();
        let school = feature(json!({ "title": "Village school" }), 0.0).to_string();
        for bad in ["", "<html>", "{\"error\":\"not found\"}", &school] {
            let mut l = Landmarks::new(rules, &settings(&region));
            let n = l.read_source(bad.as_bytes(), &region.landmark_sources[0], 1);
            assert!(n.is_err(), "{bad}");
        }
    }
}
