//! The reader for sources besides OSM. It turns a record into the same places
//! and areas that OSM data becomes, so the index and the server do not know
//! formats. The region database holds GeoJSON lines for every source; GeoNames
//! files become such lines here.

use std::borrow::Cow;
use std::io::{BufRead, Write};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};
use waypost_core::format::Fills;
use waypost_core::geo::{LocalFrame, Point};
use waypost_core::model::{Area, AreaKind, Place, PlaceKind, StrRef};

use crate::Tables;
use crate::areas::{Areas, parse_geometry};
use crate::sources::{Format, Source};
use crate::streets::Streets;

/// Outlines keep every vertex that is further than this from the simplified
/// line. An outline does not need to be exact to name a village.
const TOLERANCE_M: f64 = 15.0;
/// Columns: https://download.geonames.org/export/dump/readme.txt
const GEONAMES: [&str; 19] = [
    "geonameid",
    "name",
    "asciiname",
    "alternatenames",
    "latitude",
    "longitude",
    "feature class",
    "feature code",
    "country code",
    "cc2",
    "admin1 code",
    "admin2 code",
    "admin3 code",
    "admin4 code",
    "population",
    "elevation",
    "dem",
    "timezone",
    "modification date",
];
/// Columns: https://download.geonames.org/export/zip/readme.txt
const GEONAMES_POSTAL: [&str; 12] = [
    "country code",
    "postal code",
    "place name",
    "admin name1",
    "admin code1",
    "admin name2",
    "admin code2",
    "admin name3",
    "admin code3",
    "latitude",
    "longitude",
    "accuracy",
];
/// GeoNames codes of settlements that are gone, and of parts of a town.
const GEONAMES_SKIP: [&str; 5] = ["PPLQ", "PPLH", "PPLCH", "PPLW", "PPLX"];

struct Record {
    name: String,
    id: Option<u64>,
    /// Whether an outline is a town, if its record has the number for that.
    town: Option<bool>,
    shape: Shape,
}

enum Shape {
    Point(Point),
    /// Rings and the area in km².
    Outline(Vec<Vec<Point>>, f64),
}

/// Records kept and skipped.
#[derive(Debug, Default)]
pub struct Counts {
    pub kept: u64,
    pub skipped: u64,
}

/// Reads one source file. `dataset` is the number of the source in the index.
/// Fails when no record is usable: an empty file, an error page or the wrong
/// file must not build an index without the source.
pub fn read(
    input: impl BufRead,
    source: &Source,
    dataset: u8,
    streets: &mut Streets,
    areas: &mut Areas,
    t: &mut Tables,
) -> Result<Counts> {
    let mut n = Counts::default();
    let (mut ids, mut towns) = (0u64, 0u64);
    for (i, line) in input.lines().enumerate() {
        let line = line.with_context(|| format!("line {}", i + 1))?;
        if line.trim().is_empty() {
            continue;
        }
        let record = geojson(&line, source);
        let Some(r) = record.with_context(|| format!("line {}", i + 1))? else {
            n.skipped += 1;
            continue;
        };
        n.kept += 1;
        ids += u64::from(r.id.is_some());
        towns += u64::from(r.town.is_some());
        let id = r.id.unwrap_or(0);
        let kind = match source.rule.fills {
            Fills::Postcode => PlaceKind::Postcode,
            Fills::Place if r.town == Some(true) => PlaceKind::Town,
            Fills::Place => PlaceKind::Village,
        };
        let name = t.strings.add(&r.name);
        let name = t.names.add(name, &[]);
        match r.shape {
            Shape::Point(pt) => streets.add_place(Place {
                pt,
                name,
                kind: kind as u8,
                dataset,
                _pad: [0; 2],
                osm_id: id,
            }),
            Shape::Outline(rings, km2) => {
                let (kind, level) = match source.rule.fills {
                    Fills::Place => (AreaKind::Place, kind as u8),
                    Fills::Postcode => (AreaKind::Postcode, 0),
                };
                let area = Area {
                    name,
                    kind: kind as u8,
                    level,
                    country: [0; 2],
                    postcode: StrRef::EMPTY,
                    km2,
                    osm_id: id,
                    osm_type: 0,
                    dataset,
                    _pad: [0; 6],
                };
                areas.add(area, rings.iter().map(|r| simplify(r)).collect());
            }
        }
    }
    ensure!(n.kept > 0, "no usable record, {} skipped", n.skipped);
    // A property that no record has is most likely misspelt. In a GeoNames
    // format nobody wrote the name, and a file in its layout can be without ids.
    if source.format == Format::Geojson
        && let Some(field) = &source.fields.id
    {
        ensure!(
            ids > 0,
            "fields.id: no record has a whole number in \"{field}\""
        );
    }
    if let Some(town) = &source.fields.town {
        let field = &town.field;
        ensure!(
            towns > 0,
            "fields.town: no record has a whole number in \"{field}\""
        );
    }
    Ok(n)
}

fn geojson(line: &str, source: &Source) -> Result<Option<Record>> {
    let f: Value = serde_json::from_str(line)?;
    let (p, fields) = (&f["properties"], &source.fields);
    // Class P is settlements. Class S, for example, holds railway stations.
    if source.format == Format::Geonames
        && (p["feature class"] != "P" || GEONAMES_SKIP.iter().any(|c| p["feature code"] == *c))
    {
        return Ok(None);
    }
    let name = fields.name.iter().find_map(|field| {
        let raw = text(&p[field])?;
        match fields.replace.get(field) {
            Some(chars) => usable(
                source,
                &raw.chars()
                    .map(|c| chars.get(&c).cloned().unwrap_or_else(|| c.into()))
                    .collect::<String>(),
            ),
            None => usable(source, &raw),
        }
    });
    let Some(name) = name.filter(|n| !source.skip_names.is_match(n)) else {
        return Ok(None);
    };
    let g = &f["geometry"];
    let shape = if g["type"] == "Point" {
        let c = &g["coordinates"];
        point(c[1].as_f64(), c[0].as_f64()).map(Shape::Point)
    } else {
        parse_geometry(g).map(|(rings, km2)| Shape::Outline(rings, km2))
    };
    let number = |field: &str| text(&p[field])?.trim().parse::<u64>().ok();
    let town = fields
        .town
        .as_ref()
        .and_then(|t| Some(number(&t.field)? >= t.from));
    Ok(shape.map(|shape| Record {
        name,
        id: fields.id.as_deref().and_then(number),
        town,
        shape,
    }))
}

/// Writes a GeoNames file as GeoJSON lines: all records, all columns. A record
/// without a position gets no geometry.
pub fn geonames_records(input: impl BufRead, format: Format, out: &mut impl Write) -> Result<()> {
    let columns: &[&str] = match format {
        Format::Geonames => &GEONAMES,
        Format::GeonamesPostal => &GEONAMES_POSTAL,
        Format::Geojson => bail!("not a GeoNames format"),
    };
    for (i, line) in input.lines().enumerate() {
        let line = line.with_context(|| format!("line {}", i + 1))?;
        if line.trim().is_empty() {
            continue;
        }
        let values: Vec<&str> = line.split('\t').collect();
        ensure!(
            values.len() == columns.len(),
            "line {}: {} columns, {} expected",
            i + 1,
            values.len(),
            columns.len()
        );
        let degrees = |name: &str| {
            let at = columns.iter().position(|c| *c == name)?;
            values[at].parse::<f64>().ok()
        };
        let (lat, lon) = (degrees("latitude"), degrees("longitude"));
        let geometry =
            point(lat, lon).map(|_| json!({ "type": "Point", "coordinates": [lon, lat] }));
        let properties: Map<String, Value> = columns
            .iter()
            .zip(&values)
            .map(|(c, v)| (c.to_string(), Value::from(*v)))
            .collect();
        let record = json!({ "type": "Feature", "properties": properties, "geometry": geometry });
        writeln!(out, "{record}")?;
    }
    Ok(())
}

pub fn point(lat: Option<f64>, lon: Option<f64>) -> Option<Point> {
    Point::from_deg(lat?, lon?)
}

/// A property as text. Codes are often numbers, and some tools write 1000 as
/// 1000.0. A number that is not whole is no code.
pub fn text(v: &Value) -> Option<Cow<'_, str>> {
    match v {
        Value::String(s) => Some(s.into()),
        Value::Number(n) if n.is_u64() || n.is_i64() => Some(n.to_string().into()),
        Value::Number(n) => {
            // Up to 2^53 a float holds every whole number exactly.
            let f = n
                .as_f64()
                .filter(|f| f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_992.0)?;
            Some((f as i64).to_string().into())
        }
        _ => None,
    }
}

fn usable(source: &Source, raw: &str) -> Option<String> {
    match source.rule.fills {
        Fills::Place => clean(raw),
        Fills::Postcode => {
            let code = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            code.contains(char::is_alphanumeric).then_some(code)
        }
    }
}

/// A name without its notes, such as `(CT)`, `(Part)` or `*`, and not in
/// capitals only. `None` when fewer than two letters are left.
pub fn clean(s: &str) -> Option<String> {
    let s = without_notes(s);
    if s.chars().filter(|c| c.is_alphabetic()).count() < 2 {
        return None;
    }
    let upper = !s.chars().any(char::is_lowercase);
    let mut out = String::with_capacity(s.len());
    let mut start = true;
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
            start = true;
        }
        for c in word.chars() {
            if upper && !start {
                out.extend(c.to_lowercase());
            } else {
                out.push(c);
            }
            start = !c.is_alphanumeric();
        }
    }
    Some(out)
}

/// A name without its notes at the end, such as `(CT)`, `(Part)` or `*`.
pub fn without_notes(s: &str) -> &str {
    let mut s = s.trim();
    loop {
        let cut = match s.strip_suffix(')').and_then(|r| r.rfind('(')) {
            Some(i) => &s[..i],
            None => s,
        };
        let cut = cut.trim_end_matches('*').trim_end();
        if cut == s {
            return s;
        }
        s = cut;
    }
}

/// Douglas-Peucker on a closed ring. A ring that would collapse stays as it is.
fn simplify(ring: &[Point]) -> Vec<Point> {
    let f = LocalFrame::new(ring[0]);
    let xy: Vec<(f64, f64)> = ring.iter().map(|&p| f.xy(p)).collect();
    let last = ring.len() - 1;
    let far = (0..last)
        .max_by(|&a, &b| xy[a].0.hypot(xy[a].1).total_cmp(&xy[b].0.hypot(xy[b].1)))
        .unwrap_or(0);
    let mut keep = vec![false; ring.len()];
    for i in [0, far, last] {
        keep[i] = true;
    }
    let mut spans = vec![(0, far), (far, last)];
    while let Some((a, b)) = spans.pop() {
        let worst = (a + 1..b)
            .map(|i| (i, segment_dist(xy[i], xy[a], xy[b])))
            .max_by(|x, y| x.1.total_cmp(&y.1));
        if let Some((i, d)) = worst
            && d > TOLERANCE_M
        {
            keep[i] = true;
            spans.push((a, i));
            spans.push((i, b));
        }
    }
    let out: Vec<Point> = ring
        .iter()
        .zip(&keep)
        .filter_map(|(&p, &k)| k.then_some(p))
        .collect();
    if out.len() < 4 { ring.to_vec() } else { out }
}

fn segment_dist(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0.0 {
        (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use waypost_core::format::BuildSettings;

    use super::*;
    use crate::region::old_sources;

    fn source(text: &str) -> Source {
        let text = format!("[[source]]\nname = \"s\"\nurl = \"u\"\n{text}");
        let mut all = old_sources(&text, std::path::Path::new("")).unwrap();
        all.remove(0)
    }

    /// Outlines and points with every key that a GeoJSON source can have.
    fn outlines() -> Source {
        source(
            r#"
            format = "geojson"
            skip_names = ['\bforest', '^null$']
            [source.fields]
            name = ["title", "old_title"]
            id = "code"
            town = { field = "class", from = 800000 }
            [source.fields.replace.old_title]
            '\' = "I"
            "_" = " "
            "#,
        )
    }

    fn points() -> Source {
        source("format = \"geojson\"\nfields = { name = [\"title\"], id = \"code\" }")
    }

    fn geonames() -> Source {
        source("format = \"geonames\"")
    }

    fn postal() -> Source {
        source("format = \"geonames-postal\"")
    }

    /// The GeoJSON lines that the region database holds for a GeoNames file.
    fn stored(text: &str, format: Format) -> Result<String> {
        let mut out = Vec::new();
        geonames_records(text.as_bytes(), format, &mut out)?;
        Ok(String::from_utf8(out)?)
    }

    fn read_all(text: &str, source: &Source) -> Result<Counts> {
        let settings = BuildSettings {
            street_cell: 50_000,
            admin_cell: 500_000,
            langs: vec![],
        };
        let (mut st, mut ar) = (Streets::new(&settings), Areas::new(&settings));
        read(
            text.as_bytes(),
            source,
            1,
            &mut st,
            &mut ar,
            &mut Tables::default(),
        )
    }

    fn feature(properties: Value) -> String {
        let geometry = json!({ "type": "Point", "coordinates": [80.0, 26.0] });
        json!({ "properties": properties, "geometry": geometry }).to_string()
    }

    #[test]
    fn names_lose_notes_and_capitals() {
        let c = |s| clean(s);
        assert_eq!(c("Kundanpur (CT)").as_deref(), Some("Kundanpur"));
        assert_eq!(c("Rampur (Part) (12)").as_deref(), Some("Rampur"));
        assert_eq!(c("Mus*").as_deref(), Some("Mus"));
        assert_eq!(
            c("RAMPUR-KALAN  KHAS").as_deref(),
            Some("Rampur-Kalan Khas")
        );
        assert_eq!(c("Rampur Kalan").as_deref(), Some("Rampur Kalan"));
        assert_eq!(c(" (65)"), None);
        assert_eq!(c(""), None);
    }

    #[test]
    fn a_source_is_read_by_its_fields() {
        let source = outlines();
        let of = |title: &str, old_title: &str, class: &str| {
            let p = json!({ "title": title, "old_title": old_title, "class": class });
            let r = geojson(&feature(p), &source).unwrap();
            r.map(|r| (r.name, r.town == Some(true)))
        };
        let is = |name: &str, town| Some((name.to_string(), town));
        assert_eq!(of("Examplepur", "Other", "1"), is("Examplepur", false));
        assert_eq!(of("Kundanpur (CT)", "", "800123"), is("Kundanpur", true));
        // The characters are replaced in the property that names them only.
        assert_eq!(of("", "DAL\\P_NAGAR", ""), is("Dalip Nagar", false));
        assert_eq!(of("Dal\\pnagar", "", ""), is("Dal\\pnagar", false));
        for (title, old_title) in [("OLD FOREST", ""), ("NULL", "x"), ("", "")] {
            assert_eq!(of(title, old_title, "1"), None, "{title}");
        }
    }

    const KZ: &str =
        "1\tAksu\tAksu\t\t52.0\t76.9\tP\tPPL\tKZ\t\t\t\t\t\t0\t\t120\tAsia/Almaty\t2020-01-01";
    const CH: &str = "CH\t8001\tZ\u{fc}rich\tZH\tZH\t\t\t\t\t47.37\t8.54\t6";

    #[test]
    fn geonames_keeps_living_settlements() {
        let of = |line: &str| {
            let line = stored(line, Format::Geonames).unwrap();
            geojson(&line, &geonames()).unwrap()
        };
        let r = of(KZ).unwrap();
        assert_eq!((r.name.as_str(), r.id), ("Aksu", Some(1)));
        for (from, to) in [
            ("\tP\tPPL\t", "\tS\tRSTN\t"),
            ("\tPPL\t", "\tPPLX\t"),
            ("\tPPL\t", "\tPPLQ\t"),
            // Not a position.
            ("\t52.0\t", "\t\t"),
        ] {
            assert!(of(&KZ.replace(from, to)).is_none(), "{to}");
        }
        let line = stored(CH, Format::GeonamesPostal).unwrap();
        let r = geojson(&line, &postal()).unwrap().unwrap();
        assert_eq!((r.name.as_str(), r.id), ("8001", None));
    }

    #[test]
    fn fr_reg_3_3_codes_parents_and_other_names_are_stored() {
        let line = KZ
            .replace("\tAksu\t\t", "\tAksu\tAqsu,Ermak\t")
            .replace("\tKZ\t\t\t", "\tKZ\t\t11\t");
        let railway = KZ.replace("\tP\tPPL\t", "\tS\tRSTN\t");
        let text = stored(&format!("{line}\n{railway}\n"), Format::Geonames).unwrap();
        // All records, also those that the build does not use.
        assert_eq!(text.lines().count(), 2);
        let f: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        let p = &f["properties"];
        assert_eq!(p["alternatenames"], "Aqsu,Ermak");
        assert_eq!(p["country code"], "KZ");
        assert_eq!(p["admin1 code"], "11");
        assert_eq!(p["geonameid"], "1");
        assert_eq!(f["geometry"]["coordinates"], json!([76.9, 52.0]));
    }

    #[test]
    fn numbers_in_geojson_may_be_floats() {
        let settings = |text: &str| source(&format!("format = \"geojson\"\n{text}"));
        let codes = settings("fills = \"postcode\"\nfields = { name = [\"plz\"] }");
        let code = |v: Value| {
            let r = geojson(&feature(json!({ "plz": v })), &codes).unwrap();
            r.map(|r| r.name)
        };
        for (value, expected) in [
            (json!("01067"), Some("01067")),
            (json!(1000), Some("1000")),
            (json!(1000.0), Some("1000")),
            (json!(1000.5), None),
            (json!(1e300), None),
            (json!(null), None),
        ] {
            assert_eq!(code(value.clone()).as_deref(), expected, "{value}");
        }

        let places =
            settings("fields = { name = [\"n\"], id = \"i\", town = { field = \"t\", from = 5 } }");
        let of = |id: Value, town: Value| {
            let f = feature(json!({ "n": "Bern", "i": id, "t": town }));
            let r = geojson(&f, &places).unwrap().unwrap();
            (r.id, r.town)
        };
        assert_eq!(of(json!(7.0), json!(9.0)), (Some(7), Some(true)));
        assert_eq!(of(json!("7"), json!(4.0)), (Some(7), Some(false)));
        assert_eq!(of(json!(7.5), json!(9.5)), (None, None));
    }

    #[test]
    fn a_misspelt_id_or_town_property_fails() {
        let mut source = outlines();
        let line = feature(json!({ "title": "Examplepur", "code": 1, "class": "129" }));
        assert!(read_all(&line, &source).is_ok());
        source.fields.id = Some("codee".into());
        let e = read_all(&line, &source).unwrap_err().to_string();
        assert!(e.contains("codee"), "{e}");
        source.fields.id = None;
        source.fields.town.as_mut().unwrap().field = "clas".into();
        let e = read_all(&line, &source).unwrap_err().to_string();
        assert!(e.contains("\"clas\""), "{e}");
    }

    #[test]
    fn a_file_without_a_usable_record_fails() {
        let outline = r#"{"properties":{"title":"Examplepur","code":1,"class":"129"},"geometry":{"type":"Polygon","coordinates":[[[80.0,26.0],[80.1,26.0],[80.1,26.1],[80.0,26.0]]]}}"#;
        let point = feature(json!({ "title": "RAMPUR", "code": 2 }));
        // Prepare writes the lines and reads them once.
        let tab =
            |text: &str, s: &Source| stored(text, s.format).and_then(|lines| read_all(&lines, s));
        let n = read_all(&format!("{outline}\n{}\n", feature(json!({}))), &outlines()).unwrap();
        assert_eq!((n.kept, n.skipped), (1, 1));
        assert_eq!(read_all(&point, &points()).unwrap().kept, 1);
        assert_eq!(tab(&format!("{KZ}\n"), &geonames()).unwrap().kept, 1);
        assert_eq!(tab(&format!("{CH}\n"), &postal()).unwrap().kept, 1);
        for bad in ["", "{\"error\":\"not found\"}", "<html>", KZ] {
            assert!(read_all(bad, &outlines()).is_err(), "{bad}");
            assert!(read_all(bad, &points()).is_err(), "{bad}");
        }
        for bad in ["", "<html>", outline] {
            assert!(tab(bad, &geonames()).is_err(), "{bad}");
            assert!(tab(bad, &postal()).is_err(), "{bad}");
        }
        assert!(tab(CH, &geonames()).is_err());
        assert!(tab(KZ, &postal()).is_err());
    }

    #[test]
    fn simplify_keeps_corners_and_drops_small_bends() {
        let p = |lat, lon| Point { lat, lon };
        // About 1.1 km a side, with one bend of 1 m and one of 110 m.
        let ring = [
            p(0, 0),
            p(90, 50_000),
            p(0, 100_000),
            p(50_000, 110_000),
            p(100_000, 100_000),
            p(100_000, 0),
            p(0, 0),
        ];
        let out = simplify(&ring);
        assert_eq!(out.len(), 6);
        assert!(!out.contains(&p(90, 50_000)));
        assert_eq!(out.first(), out.last());
    }
}
