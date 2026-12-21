//! The settings file for sources besides OSM: which files, how to read them
//! and when the lookup uses them. docs/sources.md describes every key.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use regex::{RegexSet, RegexSetBuilder};
use serde::Deserialize;
use waypost_core::format::{EXTRA_MAX_DISTANCE_M, ExtraSource, Fills, UseWhen};

/// A place or an area holds the number of its source in one byte. 0 is OSM.
const MAX_SOURCES: usize = u8::MAX as usize;
const DEFAULT_MAX_DISTANCE_KM: f64 = 2.0;
/// ISO 3166-1 alpha-2, and `XK`, which OSM and GeoNames use for Kosovo.
const COUNTRIES: &str = "AD AE AF AG AI AL AM AO AQ AR AS AT AU AW AX AZ BA BB BD BE BF BG BH BI BJ \
    BL BM BN BO BQ BR BS BT BV BW BY BZ CA CC CD CF CG CH CI CK CL CM CN CO CR \
    CU CV CW CX CY CZ DE DJ DK DM DO DZ EC EE EG EH ER ES ET FI FJ FK FM FO FR \
    GA GB GD GE GF GG GH GI GL GM GN GP GQ GR GS GT GU GW GY HK HM HN HR HT HU \
    ID IE IL IM IN IO IQ IR IS IT JE JM JO JP KE KG KH KI KM KN KP KR KW KY KZ \
    LA LB LC LI LK LR LS LT LU LV LY MA MC MD ME MF MG MH MK ML MM MN MO MP MQ \
    MR MS MT MU MV MW MX MY MZ NA NC NE NF NG NI NL NO NP NR NU NZ OM PA PE PF \
    PG PH PK PL PM PN PR PS PT PW PY QA RE RO RS RU RW SA SB SC SD SE SG SH SI \
    SJ SK SL SM SN SO SR SS ST SV SX SY SZ TC TD TF TG TH TJ TK TL TM TN TO TR \
    TT TV TW TZ UA UG UM US UY UZ VA VC VE VG VI VN VU WF WS XK YE YT ZA ZM ZW";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Format {
    /// Outlines or points, one GeoJSON feature per line.
    Geojson,
    /// A GeoNames country file: settlements as points.
    Geonames,
    /// A GeoNames postcode file: postcodes as points.
    GeonamesPostal,
}

/// The GeoJSON properties to read.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fields {
    /// The first one with a usable name counts.
    pub name: Vec<String>,
    pub id: Option<String>,
    pub town: Option<Town>,
    /// Per name field, characters to replace before the name is cleaned.
    #[serde(default)]
    pub replace: HashMap<String, HashMap<char, String>>,
}

/// Outlines whose number in `field` is at least `from` are towns.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Town {
    pub field: String,
    pub from: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    source: Vec<toml::Table>,
}

/// One `[[source]]` as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    format: Format,
    url: String,
    fills: Option<Fills>,
    country: Option<String>,
    use_when: Option<Vec<UseWhen>>,
    max_distance_km: Option<f64>,
    attribution: Option<String>,
    #[serde(default)]
    skip_names: Vec<String>,
    fields: Option<Fields>,
}

/// One checked source.
#[derive(Debug)]
pub struct Source {
    pub format: Format,
    pub url: String,
    /// Names that match any of these patterns are left out.
    pub skip_names: RegexSet,
    /// Empty for the GeoNames formats.
    pub fields: Fields,
    /// The part that the index stores.
    pub rule: ExtraSource,
}

pub fn load(path: &Path) -> Result<Vec<Source>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading the settings file {}", path.display()))?;
    parse(&text).with_context(|| format!("in the settings file {}", path.display()))
}

pub fn parse(text: &str) -> Result<Vec<Source>> {
    let file: File = toml::from_str(text)?;
    ensure!(!file.source.is_empty(), "no [[source]] found");
    ensure!(
        file.source.len() <= MAX_SOURCES,
        "more than {MAX_SOURCES} sources"
    );
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (i, table) in file.source.into_iter().enumerate() {
        // Every error names the source, or its position when it has no name.
        let label = match table.get("name").and_then(toml::Value::as_str) {
            Some(name) => format!("source \"{name}\""),
            None => format!("source number {}", i + 1),
        };
        let source = table
            .try_into::<Entry>()
            .map_err(anyhow::Error::from)
            .and_then(check)
            .with_context(|| label.clone())?;
        ensure!(
            seen.insert(source.rule.name.clone()),
            "{label}: the name is used twice"
        );
        out.push(source);
    }
    Ok(out)
}

fn check(e: Entry) -> Result<Source> {
    let name_ok = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c);
    ensure!(
        !e.name.is_empty() && e.name.chars().all(name_ok) && e.name != "osm",
        "name must use a-z, 0-9, _ and - only, and must not be \"osm\""
    );
    ensure!(
        !e.url.is_empty() && !e.url.contains(char::is_whitespace),
        "url is empty or has a space"
    );

    let fixed = match e.format {
        Format::Geojson => None,
        Format::Geonames => Some(Fills::Place),
        Format::GeonamesPostal => Some(Fills::Postcode),
    };
    let fills = e.fills.or(fixed).unwrap_or(Fills::Place);
    ensure!(
        fixed.is_none_or(|f| f == fills),
        "this format cannot fill what `fills` says"
    );

    let use_when = match (fills, e.use_when) {
        (Fills::Place, None) => vec![UseWhen::NoPlace],
        (Fills::Place, Some(cases)) => cases,
        (Fills::Postcode, None) => vec![],
        (Fills::Postcode, Some(_)) => bail!("use_when is for places, not for postcodes"),
    };
    ensure!(
        fills == Fills::Postcode || !use_when.is_empty(),
        "use_when is empty: the source would never be used"
    );

    if let Some(c) = &e.country {
        ensure!(
            COUNTRIES.split(' ').any(|known| known == c),
            "country \"{c}\" is not an ISO 3166-1 alpha-2 code such as \"DE\""
        );
    }

    let max_distance_m = e.max_distance_km.unwrap_or(DEFAULT_MAX_DISTANCE_KM) * 1000.0;
    ensure!(
        max_distance_m > 0.0 && max_distance_m <= EXTRA_MAX_DISTANCE_M,
        "max_distance_km must be over 0 and at most {}",
        EXTRA_MAX_DISTANCE_M / 1000.0
    );

    let fields = match (e.format, e.fields) {
        (Format::Geojson, Some(f)) => f,
        (Format::Geojson, None) => bail!("geojson needs [source.fields] with `name`"),
        (_, Some(_)) => bail!("fields are for geojson only"),
        (_, None) => Fields::default(),
    };
    ensure!(
        e.format != Format::Geojson || !fields.name.is_empty(),
        "fields.name is empty"
    );
    ensure!(
        fills == Fills::Place || (fields.town.is_none() && fields.id.is_none()),
        "fields.town and fields.id are for places, not for postcodes"
    );
    for field in fields.replace.keys() {
        ensure!(
            fields.name.contains(field),
            "fields.replace names \"{field}\", which is not in fields.name"
        );
    }

    Ok(Source {
        format: e.format,
        url: e.url,
        skip_names: RegexSetBuilder::new(&e.skip_names)
            .case_insensitive(true)
            .build()
            .context("skip_names")?,
        fields,
        rule: ExtraSource {
            name: e.name,
            fills,
            country: e.country,
            use_when,
            max_distance_m,
            attribution: e.attribution,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GEONAMES: &str = "[[source]]\nname = \"places\"\nformat = \"geonames\"\nurl = \"u\"\n";
    const GEOJSON: &str = "[[source]]\nname = \"lines\"\nformat = \"geojson\"\nurl = \"u\"\n";

    #[test]
    fn defaults_follow_the_format() {
        let postal = GEONAMES
            .replace("places", "codes")
            .replace("geonames", "geonames-postal");
        let s = parse(&format!(
            "{GEONAMES}{postal}{GEOJSON}max_distance_km = 0.5\n[source.fields]\nname = [\"n\"]"
        ))
        .unwrap();
        let rules: Vec<_> = s.iter().map(|s| &s.rule).collect();
        assert_eq!(rules[0].fills, Fills::Place);
        assert_eq!(rules[0].use_when, [UseWhen::NoPlace]);
        assert_eq!(rules[0].max_distance_m, 2_000.0);
        assert_eq!(rules[1].fills, Fills::Postcode);
        assert!(rules[1].use_when.is_empty());
        assert_eq!(rules[2].max_distance_m, 500.0);
    }

    #[test]
    fn mistakes_fail_with_the_name_of_the_source() {
        let error = |text: &str| format!("{:#}", parse(text).unwrap_err());
        for (line, part) in [
            ("max_distance = 2", "max_distance"),
            ("use_when = [\"always\"]", "always"),
            ("use_when = []", "use_when"),
            ("fills = \"street\"", "street"),
            ("fills = \"postcode\"", "fills"),
            ("max_distance_km = 0", "max_distance_km"),
            ("max_distance_km = 51", "max_distance_km"),
            ("max_distance_km = nan", "max_distance_km"),
            ("country = \"kz\"", "country"),
            ("country = \"UK\"", "country"),
            ("skip_names = ['(forest']", "(forest"),
            ("fields = { name = [\"n\"] }", "fields"),
        ] {
            let e = error(&format!("{GEONAMES}{line}"));
            assert!(e.contains("source \"places\"") && e.contains(part), "{e}");
        }
        for (rest, part) in [
            ("", "fields"),
            ("fields = { id = \"i\" }", "name"),
            ("fields = { name = [] }", "fields.name"),
            ("fields = { name = [\"n\"], nmae = 1 }", "nmae"),
            (
                "fields = { name = [\"n\"], replace = { x = { a = \"b\" } } }",
                "\"x\"",
            ),
        ] {
            let e = error(&format!("{GEOJSON}{rest}"));
            assert!(e.contains("source \"lines\"") && e.contains(part), "{e}");
        }
        for (rest, part) in [
            (
                "use_when = [\"no_place\"]\nfields = { name = [\"n\"] }",
                "use_when",
            ),
            (
                "fields = { name = [\"n\"], town = { field = \"t\", from = 1 } }",
                "town",
            ),
            ("fields = { name = [\"n\"], id = \"i\" }", "id"),
        ] {
            let e = error(&format!("{GEOJSON}fills = \"postcode\"\n{rest}"));
            assert!(e.contains("source \"lines\"") && e.contains(part), "{e}");
        }
        let e = error(&GEONAMES.replace("\"geonames\"", "\"csv\""));
        assert!(e.contains("source \"places\"") && e.contains("csv"), "{e}");
        let e = error(&GEONAMES.replace("name = \"places\"\n", ""));
        assert!(e.contains("source number 1") && e.contains("name"), "{e}");
        let e = error(&format!("{GEONAMES}{GEONAMES}"));
        assert!(e.contains("\"places\": the name is used twice"), "{e}");
        for name in ["osm", "Big", "a b", "../x", ""] {
            assert!(parse(&GEONAMES.replace("places", name)).is_err(), "{name}");
        }
        for text in ["", "[[sources]]\nname = \"a\"", "[[source"] {
            assert!(parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn the_example_files_are_valid() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sources");
        let mut n = 0;
        for file in std::fs::read_dir(dir).unwrap() {
            load(&file.unwrap().path()).unwrap();
            n += 1;
        }
        assert!(n >= 2);
    }
}
