//! Reverse geocoding over a memory-mapped index.
//!
//! The index is immutable and shared by all threads without locks. One
//! lookup reads a few grid cells: the street, address and interpolation
//! cells within the search radius, one admin cell and the place cells around.

use std::borrow::Cow;
use std::ops::Range;
use std::path::Path;

use zerocopy::{FromBytes, Immutable, KnownLayout};

use crate::format::{
    EXTRA_MAX_DISTANCE_M, ExtraSource, Fills, FormatError, IndexFile, LANDMARK_MAX_CLASSES,
    LANDMARK_MAX_DISTANCE_M, Meta, UseWhen,
};
use crate::geo::{LocalFrame, Point, Projection, SCALE, UNITS_PER_HALF_TURN};
use crate::model::*;
use crate::pip::crosses;

/// Largest search radius a caller may ask for, in metres.
pub const MAX_RADIUS_M: f64 = 1_000.0;
/// Search radius when the caller gives none, in metres.
pub const DEFAULT_RADIUS_M: f64 = 100.0;
/// Landmarks with a general name whose village one lookup compares.
const VILLAGE_CHECKS: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    /// An address point (node or building).
    Address,
    /// A number interpolated along an `addr:interpolation` way.
    Interpolated,
    /// The nearest named street, without a house number.
    Street,
    /// No street within the radius; the nearest settlement.
    Place,
    /// Admin areas only.
    Admin,
    /// Nothing found.
    None,
}

/// Result of one lookup. Strings borrow from the index where possible.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Address<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub house_number: Option<Cow<'a, str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub street: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub road_class: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suburb: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locality: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub district: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postcode: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country_code: Option<&'a str>,
}

impl<'a> Address<'a> {
    /// The smallest settlement in the address.
    fn village(&self) -> Option<&'a str> {
        self.suburb.or(self.locality)
    }
}

/// Where an answer comes from: the OSM object or the record of another source
/// that decided the match, and the OSM data date of the index.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct Source<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub osm_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub osm_id: Option<u64>,
    /// Name of the source, set instead of the OSM fields when the match does
    /// not come from OSM.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dataset: Option<&'a str>,
    /// The record's code in `dataset`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dataset_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_date: Option<&'a str>,
}

/// The address field that names the settlement `distance_m` was measured to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DistanceTo {
    Locality,
    Suburb,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Answer<'a> {
    #[serde(rename = "match")]
    pub kind: MatchKind,
    /// Metres from the query to the matched feature (house, street or place).
    /// 0 when an area that contains the point decided the match.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance_m: Option<f64>,
    /// Only for `MatchKind::Place`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance_to: Option<DistanceTo>,
    /// Metres from the query to the house that gave the number, under
    /// `HouseMatch::Nearest` only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub house_distance_m: Option<f64>,
    pub address: Address<'a>,
    pub display: String,
    pub source: Source<'a>,
    /// Only when the query asks for landmarks and one is in reach.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub landmark: Option<NearLandmark<'a>>,
}

/// The landmark nearest to the query.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct NearLandmark<'a> {
    pub name: &'a str,
    pub class: &'a str,
    /// Metres from the query to the landmark's centre.
    pub distance_m: f64,
    /// `osm`, or the name of another source.
    pub dataset: &'a str,
}

/// Largest difference between a heading and a road, in degrees, when the
/// caller gives none.
pub const DEFAULT_BEARING_TOL_DEG: f64 = 45.0;

/// Travel direction of a vehicle, to pick the road it drives along at
/// junctions and on parallel roads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Heading {
    /// Degrees clockwise from north, in [0, 360).
    pub bearing_deg: f64,
    /// Largest accepted difference to a road segment's direction, in (0, 180].
    pub tol_deg: f64,
}

impl Heading {
    /// The direction of travel along a segment with direction `seg_deg`, or
    /// `None` when neither direction is within the tolerance.
    pub fn along(&self, seg_deg: f64) -> Option<f64> {
        self.along_dir(seg_deg).map(|(d, _)| d)
    }

    /// Like `along`, but also reports whether the segment's own direction
    /// matched (`true`) or its reverse (`false`). One-way legality needs this.
    pub fn along_dir(&self, seg_deg: f64) -> Option<(f64, bool)> {
        let diff = |d: f64| {
            let x = (d - self.bearing_deg).rem_euclid(360.0);
            x.min(360.0 - x)
        };
        let rev = (seg_deg + 180.0).rem_euclid(360.0);
        let (fwd_diff, rev_diff) = (diff(seg_deg), diff(rev));
        if fwd_diff <= self.tol_deg && fwd_diff <= rev_diff {
            Some((seg_deg, true))
        } else if rev_diff <= self.tol_deg {
            Some((rev, false))
        } else {
            None
        }
    }
}

/// Direction of segment `a`-`b` in degrees clockwise from north, or `None`
/// for a zero-length segment.
fn segment_bearing(f: &LocalFrame, a: Point, b: Point) -> Option<f64> {
    let ((ax, ay), (bx, by)) = (f.xy(a), f.xy(b));
    let (dx, dy) = (bx - ax, by - ay);
    (dx != 0.0 || dy != 0.0).then(|| dx.atan2(dy).to_degrees().rem_euclid(360.0))
}

/// Result of a snap: the nearest point on a road.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Snapped<'a> {
    pub lat: f64,
    pub lon: f64,
    /// Metres from the query point to the snapped point.
    pub distance_m: f64,
    /// Direction of the road at the snapped point, degrees clockwise from
    /// north. With a heading, the direction of travel; else the way's own direction.
    pub bearing_deg: u16,
    pub road: Road<'a>,
    pub source: Source<'a>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Road<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<&'a str>,
    pub class: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maxspeed_kmh: Option<u16>,
    pub osm_way_id: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Query {
    pub pt: Point,
    /// Search radius for houses and streets, metres. Clamped to (0, MAX_RADIUS_M].
    pub radius_m: f64,
    /// Index into the index's languages, or `None` for the `name` tag.
    pub lang: Option<u32>,
    /// Admin areas only: skip houses, streets and places.
    pub admin_only: bool,
    pub street_rule: StreetRule,
    pub house_match: HouseMatch,
    /// The landmark classes to look for, one bit per position in
    /// `LandmarkMeta::classes`. 0: no landmark, and no search for one.
    pub landmarks: u64,
}

/// How a house is tied to the road that names the street.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HouseMatch {
    /// `addr:street` equals the road name in a stored language, byte for byte.
    #[default]
    Exact,
    /// Same, but ignoring letter case and surrounding spaces, so
    /// `Улица Абая` is on `улица Абая`. The answer reports `house_distance_m`.
    Nearest,
}

impl HouseMatch {
    pub fn parse(v: &str) -> Option<HouseMatch> {
        match v {
            "exact" => Some(HouseMatch::Exact),
            "nearest" => Some(HouseMatch::Nearest),
            _ => None,
        }
    }
}

/// Which street a lookup names when a road and a house disagree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreetRule {
    /// The nearest road names the street, unless a house is closer than
    /// every road: then that house's street and number. The legacy geocoder's rule.
    #[default]
    Hybrid,
    /// The nearest road always names the street. A house number comes only
    /// from a house on that road.
    Road,
}

impl StreetRule {
    pub fn parse(v: &str) -> Option<StreetRule> {
        match v {
            "hybrid" => Some(StreetRule::Hybrid),
            "road" => Some(StreetRule::Road),
            _ => None,
        }
    }
}

/// Validated byte range of one section.
#[derive(Clone)]
struct Sec(Range<usize>);

macro_rules! sections {
    ($secs:ident: $($field:ident: $name:expr),* $(,)?) => {
        struct $secs { $($field: Sec,)* }
        impl $secs {
            fn load(f: &IndexFile) -> Result<$secs, FormatError> {
                Ok($secs { $($field: Sec(range(f, $name)?),)* })
            }
        }
    };
}

sections! {
    Secs:
    strings: sec::STRINGS, names: sec::NAMES, name_alts: sec::NAME_ALTS,
    nodes: sec::NODES, ways: sec::WAYS, pieces: sec::PIECES,
    piece_grid: sec::PIECE_GRID, piece_ids: sec::PIECE_IDS,
    addrs: sec::ADDRS, addr_grid: sec::ADDR_GRID, addr_ids: sec::ADDR_IDS,
    interps: sec::INTERPS, interp_grid: sec::INTERP_GRID, interp_ids: sec::INTERP_IDS,
    places: sec::PLACES, place_grid: sec::PLACE_GRID, place_ids: sec::PLACE_IDS,
    areas: sec::AREAS, area_points: sec::AREA_POINTS, area_edges: sec::AREA_EDGES,
    area_cells: sec::AREA_CELLS, area_grid: sec::AREA_GRID,
}

sections! {
    LandmarkSecs:
    records: sec::LANDMARKS, grid: sec::LANDMARK_GRID, ids: sec::LANDMARK_IDS,
}

fn range(f: &IndexFile, name: &str) -> Result<Range<usize>, FormatError> {
    let s = f
        .meta()
        .sections
        .iter()
        .find(|s| s.name == name)
        .ok_or_else(|| FormatError::MissingSection(name.to_string()))?;
    Ok(s.offset as usize..(s.offset + s.len) as usize)
}

pub struct Index {
    file: IndexFile,
    s: Secs,
    /// Set when the metadata has landmarks.
    landmarks: Option<LandmarkSecs>,
    street_grid: GridSpec,
    admin_grid: GridSpec,
}

/// A record of a source besides OSM, or the OSM place that wins over it.
struct Extra<'a> {
    dist: f64,
    name: &'a str,
    dataset: u8,
    id: u64,
    /// The point is inside the record's outline.
    inside: bool,
}

/// Best candidate of one kind: distance and id.
#[derive(Clone, Copy)]
struct Best {
    dist: f64,
    id: u32,
    t: f64,
}

impl Index {
    pub fn open(path: impl AsRef<Path>) -> Result<Index, FormatError> {
        let file = IndexFile::open(path)?;
        let s = Secs::load(&file)?;
        let landmarks = match file.meta().landmarks {
            Some(_) => Some(LandmarkSecs::load(&file)?),
            None => None,
        };
        let idx = Index {
            street_grid: GridSpec {
                size: file.meta().settings.street_cell,
            },
            admin_grid: GridSpec {
                size: file.meta().settings.admin_cell,
            },
            file,
            s,
            landmarks,
        };
        idx.validate()?;
        Ok(idx)
    }

    /// Checks record sizes and that every cross-reference stays in bounds,
    /// so lookups can index without panicking on a damaged file.
    fn validate(&self) -> Result<(), FormatError> {
        if self.street_grid.size <= 0 || self.admin_grid.size <= 0 {
            return Err(FormatError::Corrupt(
                "grid cell size is not positive".into(),
            ));
        }
        let bad = |what: &str| FormatError::Corrupt(format!("{what} out of bounds"));
        let extra = &self.meta().extra;
        if extra.len() > u8::MAX as usize {
            return Err(bad("number of sources"));
        }
        for e in extra {
            if !(e.max_distance_m > 0.0 && e.max_distance_m <= EXTRA_MAX_DISTANCE_M) {
                return Err(bad(&format!("max_distance_m of source {}", e.name)));
            }
            let code = e.country.as_deref().unwrap_or("XX").as_bytes();
            if code.len() != 2 || !code.iter().all(u8::is_ascii_uppercase) {
                return Err(FormatError::Corrupt(format!(
                    "country of source {} is not a two-letter code",
                    e.name
                )));
            }
        }
        let dataset_ok = |d: u8| d as usize <= extra.len();
        let n_strings = self.bytes(&self.s.strings).len() as u64;
        let str_ok = |r: StrRef| r.off as u64 + r.len as u64 <= n_strings;
        let n_names = self.view::<NameRec>("names", &self.s.names)?.len();
        let n_alts = self.view::<NameAlt>("name_alts", &self.s.name_alts)?.len();
        let name_ok = |n: NameId| n == NONE || (n as usize) < n_names;
        for n in self.view::<NameRec>("names", &self.s.names)? {
            if !str_ok(n.default)
                || (n.alt_off as usize)
                    .checked_add(n.alt_n as usize)
                    .is_none_or(|s| s > n_alts)
            {
                return Err(bad("name"));
            }
        }
        for a in self.view::<NameAlt>("name_alts", &self.s.name_alts)? {
            if !str_ok(a.s) {
                return Err(bad("name translation"));
            }
        }
        let n_nodes = self.view::<Point>("nodes", &self.s.nodes)?.len() as u64;
        let n_ways = self.view::<Way>("ways", &self.s.ways)?.len();
        for w in self.view::<Way>("ways", &self.s.ways)? {
            if !name_ok(w.name) {
                return Err(bad("way name"));
            }
        }
        for p in self.view::<Piece>("pieces", &self.s.pieces)? {
            if p.n < 2
                || p.node_off
                    .checked_add(p.n as u64)
                    .is_none_or(|s| s > n_nodes)
                || p.way as usize >= n_ways
            {
                return Err(bad("piece"));
            }
        }
        for a in self.view::<Addr>("addrs", &self.s.addrs)? {
            if ![a.housenumber, a.street, a.place, a.postcode, a.city]
                .into_iter()
                .all(str_ok)
            {
                return Err(bad("address"));
            }
        }
        for i in self.view::<Interp>("interps", &self.s.interps)? {
            if i.n < 2
                || i.node_off
                    .checked_add(i.n as u64)
                    .is_none_or(|s| s > n_nodes)
                || !str_ok(i.street)
            {
                return Err(bad("interpolation"));
            }
        }
        for p in self.view::<Place>("places", &self.s.places)? {
            if !name_ok(p.name) || !dataset_ok(p.dataset) {
                return Err(bad("place"));
            }
        }
        let n_area_pts = self
            .view::<Point>("area_points", &self.s.area_points)?
            .len() as u64;
        let n_areas = self.view::<Area>("areas", &self.s.areas)?.len();
        for a in self.view::<Area>("areas", &self.s.areas)? {
            if !name_ok(a.name) || !str_ok(a.postcode) || !dataset_ok(a.dataset) {
                return Err(bad("area"));
            }
        }
        let edges = self.view::<u64>("area_edges", &self.s.area_edges)?;
        if edges
            .iter()
            .any(|&e| e.checked_add(1).is_none_or(|x| x >= n_area_pts))
        {
            return Err(bad("area edge"));
        }
        let cells = self.view::<AreaCell>("area_cells", &self.s.area_cells)?;
        for c in cells {
            if c.area as usize >= n_areas
                || c.edge_off
                    .checked_add(c.edge_n as u64)
                    .is_none_or(|s| s > edges.len() as u64)
            {
                return Err(bad("area cell"));
            }
        }
        let n_pieces = self.view::<Piece>("pieces", &self.s.pieces)?.len();
        let n_addrs = self.view::<Addr>("addrs", &self.s.addrs)?.len();
        let n_interps = self.view::<Interp>("interps", &self.s.interps)?.len();
        let n_places = self.view::<Place>("places", &self.s.places)?.len();
        // (grid name, grid, id list or None for area cells, records the ids point at)
        let mut grids = vec![
            (
                "piece_grid",
                &self.s.piece_grid,
                Some(("piece_ids", &self.s.piece_ids)),
                n_pieces,
            ),
            (
                "addr_grid",
                &self.s.addr_grid,
                Some(("addr_ids", &self.s.addr_ids)),
                n_addrs,
            ),
            (
                "interp_grid",
                &self.s.interp_grid,
                Some(("interp_ids", &self.s.interp_ids)),
                n_interps,
            ),
            (
                "place_grid",
                &self.s.place_grid,
                Some(("place_ids", &self.s.place_ids)),
                n_places,
            ),
            ("area_grid", &self.s.area_grid, None, cells.len()),
        ];
        if let Some((meta, secs)) = self.meta().landmarks.as_ref().zip(self.landmarks.as_ref()) {
            let (classes, sources) = (&meta.classes, &meta.sources);
            if classes.len() > LANDMARK_MAX_CLASSES || sources.len() > u8::MAX as usize {
                return Err(bad("number of landmark classes or sources"));
            }
            for c in classes {
                if !(c.max_distance_m > 0.0 && c.max_distance_m <= LANDMARK_MAX_DISTANCE_M) {
                    return Err(bad(&format!("max_distance_m of landmark class {}", c.name)));
                }
            }
            let records = self.view::<Landmark>("landmarks", &secs.records)?;
            for l in records {
                if l.name as usize >= n_names
                    || l.class as usize >= classes.len()
                    || l.dataset as usize > sources.len()
                    || Point::from_deg(l.pt.lat_deg(), l.pt.lon_deg()).is_none()
                {
                    return Err(bad("landmark"));
                }
            }
            grids.push((
                "landmark_grid",
                &secs.grid,
                Some(("landmark_ids", &secs.ids)),
                records.len(),
            ));
        }
        for (name, sec, ids, n_targets) in grids {
            let g = self.view::<GridCell>(name, sec)?;
            if g.windows(2).any(|w| w[0].key >= w[1].key) {
                return Err(FormatError::Corrupt(format!("{name} is not sorted")));
            }
            let n_ids = match ids {
                Some((ids_name, ids_sec)) => {
                    let ids = self.view::<u32>(ids_name, ids_sec)?;
                    if ids.iter().any(|&id| id as usize >= n_targets) {
                        return Err(bad(ids_name));
                    }
                    ids.len()
                }
                None => n_targets,
            };
            if g.iter().any(|c| {
                c.off
                    .checked_add(c.n as u64)
                    .is_none_or(|s| s > n_ids as u64)
            }) {
                return Err(bad(name));
            }
        }
        Ok(())
    }

    pub fn meta(&self) -> &Meta {
        self.file.meta()
    }

    /// Touches every page of the index. Call before reporting ready.
    pub fn warm(&self) -> u64 {
        self.file.warm()
    }

    fn bytes(&self, s: &Sec) -> &[u8] {
        &self.file_bytes()[s.0.clone()]
    }

    fn file_bytes(&self) -> &[u8] {
        // The whole map; sections were bounds-checked at open.
        self.file.bytes_all()
    }

    fn view<T: FromBytes + Immutable + KnownLayout>(
        &self,
        name: &str,
        s: &Sec,
    ) -> Result<&[T], FormatError> {
        <[T]>::ref_from_bytes(self.bytes(s)).map_err(|_| FormatError::BadSection {
            name: name.to_string(),
            reason: "record size or alignment".into(),
        })
    }

    /// A section known to be valid since `open`.
    fn v<T: FromBytes + Immutable + KnownLayout>(&self, s: &Sec) -> &[T] {
        <[T]>::ref_from_bytes(self.bytes(s)).unwrap_or(&[])
    }

    fn str(&self, r: StrRef) -> Option<&str> {
        if r.is_empty() {
            return None;
        }
        let b = self.bytes(&self.s.strings);
        std::str::from_utf8(&b[r.off as usize..(r.off + r.len) as usize]).ok()
    }

    fn name(&self, id: NameId, lang: Option<u32>) -> Option<&str> {
        let n = self.v::<NameRec>(&self.s.names).get(id as usize)?;
        if let Some(l) = lang {
            let alts = &self.v::<NameAlt>(&self.s.name_alts)
                [n.alt_off as usize..(n.alt_off + n.alt_n) as usize];
            if let Some(a) = alts.iter().find(|a| a.lang == l) {
                return self.str(a.s);
            }
        }
        self.str(n.default)
    }

    /// Ids in all grid cells within `radius_m` of `pt`.
    fn ids_near<'s>(
        &'s self,
        grid: &GridSpec,
        cells: &'s Sec,
        ids: &'s Sec,
        pt: Point,
        radius_m: f64,
    ) -> impl Iterator<Item = u32> + 's {
        let f = LocalFrame::new(pt);
        let (sw, ne) = (
            f.point_at(-radius_m, -radius_m),
            f.point_at(radius_m, radius_m),
        );
        let cells: &[GridCell] = self.v(cells);
        let ids: &[u32] = self.v(ids);
        let dlon = f.lon_half_span(radius_m);
        // Near the antimeridian the box wraps; split columns in that case.
        let col_ranges: Vec<(u32, u32)> = if dlon >= UNITS_PER_HALF_TURN {
            vec![(0, grid.cols() - 1)]
        } else if sw.lon <= ne.lon {
            vec![(grid.col(sw.lon), grid.col(ne.lon))]
        } else {
            vec![(grid.col(sw.lon), grid.cols() - 1), (0, grid.col(ne.lon))]
        };
        let (r0, r1) = (grid.row(sw.lat), grid.row(ne.lat));
        (r0..=r1)
            .flat_map(move |r| {
                col_ranges
                    .clone()
                    .into_iter()
                    .flat_map(move |(c0, c1)| (c0..=c1).map(move |c| GridSpec::key(r, c)))
            })
            .filter_map(move |k| find_cell(cells, k))
            .flat_map(move |c| {
                ids[c.off as usize..(c.off + c.n as u64) as usize]
                    .iter()
                    .copied()
            })
    }

    /// Nearest road segment within `radius` among ways that `keep` accepts
    /// and, with a heading, whose direction matches it. Returns the way (in
    /// `Best::id`), the projection onto the segment and the segment direction.
    fn nearest_piece(
        &self,
        f: &LocalFrame,
        radius: f64,
        heading: Option<Heading>,
        keep: impl Fn(&Way) -> bool,
    ) -> Option<(Best, Projection, f64)> {
        let pieces: &[Piece] = self.v(&self.s.pieces);
        let nodes: &[Point] = self.v(&self.s.nodes);
        let ways: &[Way] = self.v(&self.s.ways);
        let mut best: Option<(Best, Projection, f64)> = None;
        for id in self.ids_near(
            &self.street_grid,
            &self.s.piece_grid,
            &self.s.piece_ids,
            f.origin(),
            radius,
        ) {
            let p = &pieces[id as usize];
            if !keep(&ways[p.way as usize]) {
                continue;
            }
            let pts = &nodes[p.node_off as usize..(p.node_off + p.n as u64) as usize];
            for w in pts.windows(2) {
                let pr = f.project(w[0], w[1]);
                if pr.dist > radius || best.is_some_and(|(b, _, _)| pr.dist >= b.dist) {
                    continue;
                }
                let seg = segment_bearing(f, w[0], w[1]);
                let dir = match (heading, seg) {
                    (None, s) => s.unwrap_or(0.0),
                    (Some(h), Some(s)) => match h.along_dir(s) {
                        Some((d, fwd)) => {
                            let ow = ways[p.way as usize].oneway;
                            if (ow == 1 && !fwd) || (ow == 2 && fwd) {
                                continue;
                            }
                            d
                        }
                        None => continue,
                    },
                    (Some(_), None) => continue,
                };
                best = Some((
                    Best {
                        dist: pr.dist,
                        id: p.way,
                        t: pr.t,
                    },
                    pr,
                    dir,
                ));
            }
        }
        best
    }

    /// The nearest point on a road within `radius_m` (clamped to
    /// `MAX_RADIUS_M`), or `None` when there is no road that close. With
    /// `vehicle_only`, pedestrian ways are skipped. With a heading, only road
    /// segments that run that way count, and a one-way road only in its legal
    /// direction.
    pub fn snap(
        &self,
        pt: Point,
        radius_m: f64,
        lang: Option<u32>,
        vehicle_only: bool,
        heading: Option<Heading>,
    ) -> Option<Snapped<'_>> {
        let radius = if radius_m > 0.0 {
            radius_m.min(MAX_RADIUS_M)
        } else {
            DEFAULT_RADIUS_M
        };
        let f = LocalFrame::new(pt);
        let (b, pr, dir) = self.nearest_piece(&f, radius, heading, |w| {
            !vehicle_only || RoadClass::from_u8(w.class) != RoadClass::Pedestrian
        })?;
        let way = &self.v::<Way>(&self.s.ways)[b.id as usize];
        let at = f.point_at(pr.x, pr.y);
        Some(Snapped {
            lat: at.lat_deg(),
            lon: at.lon_deg(),
            distance_m: (b.dist * 10.0).round() / 10.0,
            bearing_deg: (dir.round() as u16) % 360,
            road: Road {
                name: if way.name == NONE {
                    None
                } else {
                    self.name(way.name, lang)
                },
                class: RoadClass::from_u8(way.class).as_str(),
                maxspeed_kmh: (way.maxspeed > 0).then_some(way.maxspeed),
                osm_way_id: way.osm_id,
            },
            source: self.source(Some((OsmType::Way, way.osm_id))),
        })
    }

    /// Nearest address point within `radius` whose `addr:street` passes `keep`.
    fn nearest_addr(
        &self,
        f: &LocalFrame,
        radius: f64,
        keep: impl Fn(StrRef) -> bool,
    ) -> Option<Best> {
        let addrs: &[Addr] = self.v(&self.s.addrs);
        let mut best: Option<Best> = None;
        for id in self.ids_near(
            &self.street_grid,
            &self.s.addr_grid,
            &self.s.addr_ids,
            f.origin(),
            radius,
        ) {
            let ad = &addrs[id as usize];
            if !keep(ad.street) {
                continue;
            }
            let d = f.dist(ad.pt);
            if d <= radius && best.is_none_or(|b| d < b.dist) {
                best = Some(Best {
                    dist: d,
                    id,
                    t: 0.0,
                });
            }
        }
        best
    }

    /// Nearest interpolation way whose street passes `keep`, with `t` as the
    /// fraction of its length.
    fn nearest_interp(
        &self,
        f: &LocalFrame,
        radius: f64,
        keep: impl Fn(StrRef) -> bool,
    ) -> Option<Best> {
        let interps: &[Interp] = self.v(&self.s.interps);
        let nodes: &[Point] = self.v(&self.s.nodes);
        let mut best: Option<Best> = None;
        for id in self.ids_near(
            &self.street_grid,
            &self.s.interp_grid,
            &self.s.interp_ids,
            f.origin(),
            radius,
        ) {
            let it = &interps[id as usize];
            if !keep(it.street) {
                continue;
            }
            let pts = &nodes[it.node_off as usize..(it.node_off + it.n as u64) as usize];
            let (mut along, mut total) = (0.0, 0.0);
            let (mut bd, mut bt) = (f64::MAX, 0.0);
            for w in pts.windows(2) {
                let pr = f.project(w[0], w[1]);
                if pr.dist < bd {
                    bd = pr.dist;
                    bt = along + pr.t * pr.seg_len;
                }
                along += pr.seg_len;
                total += pr.seg_len;
            }
            if total > 0.0 && bd <= radius && best.is_none_or(|b| bd < b.dist) {
                best = Some(Best {
                    dist: bd,
                    id,
                    t: bt / total,
                });
            }
        }
        best
    }

    /// Nearest OSM place node whose own radius covers the point.
    fn place_near(&self, f: &LocalFrame, want: fn(PlaceKind) -> bool) -> Option<(f64, &Place)> {
        let places: &[Place] = self.v(&self.s.places);
        let mut best: Option<(f64, f64, &Place)> = None;
        for id in self.ids_near(
            &self.admin_grid,
            &self.s.place_grid,
            &self.s.place_ids,
            f.origin(),
            PLACE_MAX_RADIUS_M,
        ) {
            let p = &places[id as usize];
            let Some(kind) = PlaceKind::from_u8(p.kind) else {
                continue;
            };
            if p.dataset != OSM || !want(kind) {
                continue;
            }
            let d = f.dist(p.pt);
            let score = d / kind.radius_m();
            if score <= 1.0 && best.is_none_or(|(s, _, _)| score < s) {
                best = Some((score, d, p));
            }
        }
        best.map(|(_, d, p)| (d, p))
    }

    /// The nearest place of one dataset within `max_m` that `keep` accepts.
    fn nearest_place(
        &self,
        f: &LocalFrame,
        dataset: u8,
        max_m: f64,
        keep: impl Fn(&Place) -> bool,
    ) -> Option<(f64, &Place)> {
        let places: &[Place] = self.v(&self.s.places);
        let mut best: Option<(f64, &Place)> = None;
        for id in self.ids_near(
            &self.admin_grid,
            &self.s.place_grid,
            &self.s.place_ids,
            f.origin(),
            max_m,
        ) {
            let p = &places[id as usize];
            if p.dataset != dataset {
                continue;
            }
            let d = f.dist(p.pt);
            if d <= max_m && best.is_none_or(|(b, _)| d < b) && keep(p) {
                best = Some((d, p));
            }
        }
        best
    }

    /// The sources besides OSM to ask, in their order, with their dataset.
    /// `case` is set for places and `None` for postcodes. `country` is the
    /// point's country in OSM, if known.
    fn asked(
        &self,
        case: Option<UseWhen>,
        country: Option<&str>,
    ) -> impl Iterator<Item = (u8, &ExtraSource)> {
        (1..=u8::MAX).zip(&self.meta().extra).filter(move |(_, e)| {
            let asked = match case {
                Some(c) => e.fills == Fills::Place && e.use_when.contains(&c),
                None => e.fills == Fills::Postcode,
            };
            let abroad = e
                .country
                .as_deref()
                .zip(country)
                .is_some_and(|(a, b)| a != b);
            asked && !abroad
        })
    }

    /// The first answer of the sources in `asked`: the smallest outline around
    /// the point, else the nearest point. `outlines` are the areas around the
    /// point that are not from OSM.
    fn extra(
        &self,
        f: &LocalFrame,
        case: Option<UseWhen>,
        country: Option<&str>,
        outlines: &[&Area],
        lang: Option<u32>,
        keep: impl Fn(NameId) -> bool,
    ) -> Option<Extra<'_>> {
        for (dataset, e) in self.asked(case, country) {
            let outline = outlines
                .iter()
                .filter(|a| a.dataset == dataset && keep(a.name))
                // Next to the name of a city or a boundary, the outline of a
                // town adds nothing.
                .filter(|a| case == Some(UseWhen::NoPlace) || a.level != PlaceKind::Town as u8)
                .min_by(|a, b| a.km2.total_cmp(&b.km2));
            let (dist, name, id) = match outline {
                Some(a) => (0.0, a.name, a.osm_id),
                None => match self.nearest_place(f, dataset, e.max_distance_m, |p| keep(p.name)) {
                    Some((d, p)) => (d, p.name, p.osm_id),
                    None => continue,
                },
            };
            if let Some(name) = self.name(name, lang) {
                return Some(Extra {
                    dist,
                    name,
                    dataset,
                    id,
                    inside: outline.is_some(),
                });
            }
        }
        None
    }

    /// The settlement that another source names in this `case`. A name equal to
    /// the `locality` that OSM gives says nothing new. An OSM village in reach,
    /// outranked by a city or a boundary, wins over a point of a source. No
    /// answer when a village with the name of the `locality` is nearer.
    fn extra_place(
        &self,
        f: &LocalFrame,
        case: UseWhen,
        locality: Option<NameId>,
        country: Option<&str>,
        outlines: &[&Area],
        lang: Option<u32>,
    ) -> Option<Extra<'_>> {
        let fold = |id: NameId| self.all_names(id).into_iter().map(str::to_lowercase);
        let known: Vec<String> = locality.into_iter().flat_map(fold).collect();
        let new = |id: NameId| known.is_empty() || !fold(id).any(|n| known.contains(&n));
        let mut found = self.extra(f, Some(case), country, outlines, lang, new)?;
        let village = |k| matches!(k, PlaceKind::Village | PlaceKind::Hamlet);
        if !found.inside
            && let Some((dist, p)) = self.place_near(f, village)
            && new(p.name)
            && let Some(name) = self.name(p.name, lang)
        {
            found = Extra {
                dist,
                name,
                dataset: OSM,
                id: p.osm_id,
                inside: false,
            };
        }
        if found.inside || known.is_empty() {
            return Some(found);
        }
        let own_village =
            |p: &Place| PlaceKind::from_u8(p.kind).is_some_and(village) && !new(p.name);
        let own_nearer = |dataset: u8, max_m: f64| {
            outlines
                .iter()
                .any(|a| a.dataset == dataset && a.level != PlaceKind::Town as u8 && !new(a.name))
                || self
                    .nearest_place(f, dataset, max_m, own_village)
                    .is_some_and(|(d, _)| d < found.dist)
        };
        let nearer = own_nearer(OSM, found.dist)
            || self
                .asked(Some(case), country)
                .any(|(dataset, e)| own_nearer(dataset, e.max_distance_m.min(found.dist)));
        (!nearer).then_some(found)
    }

    /// The nearest landmark of the classes that the query asks for, each within
    /// the distance of its class. One with a general name counts only in the
    /// `village` of the point.
    fn landmark(
        &self,
        f: &LocalFrame,
        q: &Query,
        village: Option<&str>,
    ) -> Option<NearLandmark<'_>> {
        if q.landmarks == 0 {
            return None;
        }
        let secs = self.landmarks.as_ref()?;
        let meta = self.meta().landmarks.as_ref()?;
        // How far a class reaches, 0 when it is not asked for.
        let reach = |class: usize| match (q.landmarks >> class) & 1 {
            1 => meta.classes[class].max_distance_m,
            _ => 0.0,
        };
        let max_m = (0..meta.classes.len()).map(reach).fold(0.0, f64::max);
        let records: &[Landmark] = self.v(&secs.records);
        let mut near: Vec<(f64, &Landmark)> = self
            .ids_near(&self.admin_grid, &secs.grid, &secs.ids, f.origin(), max_m)
            .map(|id| &records[id as usize])
            .map(|l| (f.dist(l.pt), l))
            .filter(|(d, l)| {
                let reach = reach(l.class as usize);
                reach > 0.0 && *d <= reach
            })
            .collect();
        near.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut checks = 0;
        let (dist, l) = near.into_iter().find(|(_, l)| {
            if l.flags & GENERAL_NAME == 0 {
                return true;
            }
            if village.is_none() || checks == VILLAGE_CHECKS {
                return false;
            }
            checks += 1;
            let there = self.lookup(&Query {
                pt: l.pt,
                landmarks: 0,
                ..*q
            });
            there.address.village() == village
        })?;
        Some(NearLandmark {
            name: self.name(l.name, q.lang)?,
            class: &meta.classes[l.class as usize].name,
            distance_m: (dist * 10.0).round() / 10.0,
            dataset: match l.dataset {
                OSM => "osm",
                n => &meta.sources[n as usize - 1].name,
            },
        })
    }

    /// Areas containing the point, by exact test against the cell's edges.
    fn areas_at(&self, pt: Point) -> impl Iterator<Item = &Area> {
        let grid: &[GridCell] = self.v(&self.s.area_grid);
        let cells: &[AreaCell] = self.v(&self.s.area_cells);
        let edges: &[u64] = self.v(&self.s.area_edges);
        let points: &[Point] = self.v(&self.s.area_points);
        let areas: &[Area] = self.v(&self.s.areas);
        let (r, c) = (self.admin_grid.row(pt.lat), self.admin_grid.col(pt.lon));
        let (sw, ne) = self.admin_grid.bounds(r, c);
        let center = Point {
            lat: ((sw.lat as i64 + ne.lat as i64) / 2) as i32,
            lon: ((sw.lon as i64 + ne.lon as i64) / 2) as i32,
        };
        let run = find_cell(grid, GridSpec::key(r, c)).map_or(&[][..], |g| {
            &cells[g.off as usize..(g.off + g.n as u64) as usize]
        });
        run.iter().filter_map(move |ac| {
            let mut inside = ac.center_inside == 1;
            for &e in &edges[ac.edge_off as usize..(ac.edge_off + ac.edge_n as u64) as usize] {
                if crosses(center, pt, points[e as usize], points[e as usize + 1]) {
                    inside = !inside;
                }
            }
            inside.then(|| &areas[ac.area as usize])
        })
    }

    /// The answer source for an OSM object, or for the index alone.
    fn source(&self, osm: Option<(OsmType, u64)>) -> Source<'_> {
        Source {
            osm_type: osm.map(|(t, _)| t.as_str()),
            osm_id: osm.map(|(_, id)| id),
            dataset: None,
            dataset_id: None,
            data_date: self.meta().data_date.as_deref(),
        }
    }

    /// The default name and every translation of a name.
    fn all_names(&self, id: NameId) -> Vec<&str> {
        let Some(n) = self.v::<NameRec>(&self.s.names).get(id as usize) else {
            return Vec::new();
        };
        let alts = &self.v::<NameAlt>(&self.s.name_alts)
            [n.alt_off as usize..(n.alt_off + n.alt_n) as usize];
        std::iter::once(n.default)
            .chain(alts.iter().map(|a| a.s))
            .filter_map(|r| self.str(r))
            .collect()
    }

    pub fn lookup(&self, q: &Query) -> Answer<'_> {
        let radius = if q.radius_m > 0.0 {
            q.radius_m.min(MAX_RADIUS_M)
        } else {
            DEFAULT_RADIUS_M
        };
        let f = LocalFrame::new(q.pt);
        let mut a = Address::default();

        // Admin fields: smallest matching area per field.
        let mut best_km2 = [f64::MAX; 6];
        let (state, district, city, suburb, country, postcode) = (0, 1, 2, 3, 4, 5);
        let mut set = |slot: usize, km2: f64| {
            if km2 < best_km2[slot] {
                best_km2[slot] = km2;
                true
            } else {
                false
            }
        };
        // The smallest area that filled a field, and the area that named the locality.
        let mut finest: Option<(f64, (OsmType, u64))> = None;
        let mut locality_area: Option<(OsmType, u64)> = None;
        // The name of that area, unless it is a village.
        let mut boundary: Option<NameId> = None;
        // Areas of the other sources. They fill gaps at the end.
        let mut outlines: Vec<&Area> = Vec::new();
        for area in self.areas_at(q.pt) {
            if area.dataset != OSM {
                outlines.push(area);
                continue;
            }
            let name = || self.name(area.name, q.lang);
            let osm = (
                OsmType::from_u8(area.osm_type).unwrap_or(OsmType::Way),
                area.osm_id,
            );
            let mut used = false;
            if area.kind == AreaKind::Admin as u8 {
                let slot = match area.level {
                    2 => country,
                    3 | 4 => state,
                    5 | 6 => district,
                    7 | 8 => city,
                    _ => suburb,
                };
                if set(slot, area.km2) {
                    used = true;
                    match slot {
                        0 => a.state = name(),
                        1 => a.district = name(),
                        2 => {
                            a.locality = name();
                            locality_area = Some(osm);
                            boundary = Some(area.name);
                        }
                        3 => a.suburb = name(),
                        _ => {
                            a.country = name();
                            if area.country != [0, 0] {
                                a.country_code = std::str::from_utf8(&area.country).ok();
                            }
                        }
                    }
                }
            } else if area.kind == AreaKind::Place as u8 {
                match PlaceKind::from_u8(area.level) {
                    Some(k) if k.is_locality() => {
                        if set(city, area.km2) {
                            used = true;
                            a.locality = name();
                            locality_area = Some(osm);
                            // The boundary of a village is exact enough.
                            boundary = (k <= PlaceKind::Town).then_some(area.name);
                        }
                    }
                    Some(_) if set(suburb, area.km2) => {
                        used = true;
                        a.suburb = name();
                    }
                    Some(_) => {}
                    None => {}
                }
            }
            if !area.postcode.is_empty() && set(postcode, area.km2) {
                used = true;
                a.postcode = self.str(area.postcode);
            }
            if used && finest.is_none_or(|(km2, _)| area.km2 < km2) {
                finest = Some((area.km2, osm));
            }
        }
        let finest = finest.map(|(_, osm)| osm);

        if q.admin_only {
            let (kind, dist) = match finest {
                Some(_) => (MatchKind::Admin, Some(0.0)),
                None => (MatchKind::None, None),
            };
            return self.finish(kind, dist, a, self.source(finest));
        }

        // The street is the nearest named road: for vehicles, the road they
        // are on. A house number comes only from a house on that road. With
        // no road in range (or, under Hybrid, a house nearer than any road),
        // the nearest house names the address.
        let street = self
            .nearest_piece(&f, radius, None, |w| w.name != NONE)
            .map(|(b, pr, _)| (b, pr));
        let addrs: &[Addr] = self.v(&self.s.addrs);
        let interps: &[Interp] = self.v(&self.s.interps);
        let ways: &[Way] = self.v(&self.s.ways);
        // Hybrid: a house closer than every road takes over the address.
        let street = match (q.street_rule, street) {
            (StreetRule::Hybrid, Some((b, pr))) => {
                let closer = self.nearest_addr(&f, b.dist, |_| true);
                if closer.is_some_and(|h| h.dist < b.dist) {
                    None
                } else {
                    Some((b, pr))
                }
            }
            (_, s) => s,
        };
        // A house is on the road when its `addr:street` equals the road name
        // in any stored language, for example `name:ru` where `name` is Kazakh.
        let road_names = street.map_or(Vec::new(), |(b, _)| {
            self.all_names(ways[b.id as usize].name)
        });
        let nearest = q.house_match == HouseMatch::Nearest;
        let fold = |s: &str| s.trim().to_lowercase();
        let road_folded: Vec<String> = if nearest {
            road_names.iter().map(|n| fold(n)).collect()
        } else {
            Vec::new()
        };
        let keep = |s: StrRef| match street {
            Some(_) if nearest => self
                .str(s)
                .is_some_and(|hs| road_folded.contains(&fold(hs))),
            Some(_) => self.str(s).is_some_and(|hs| road_names.contains(&hs)),
            None => true,
        };
        let addr = self.nearest_addr(&f, radius, keep);
        let interp = self.nearest_interp(&f, radius, keep);

        // The nearest house: an address point, or an interpolated number.
        let house = match (addr, interp) {
            (Some(ad), Some(it)) if it.dist < ad.dist => Some((MatchKind::Interpolated, it)),
            (Some(ad), _) => Some((MatchKind::Address, ad)),
            (None, Some(it)) => Some((MatchKind::Interpolated, it)),
            (None, None) => None,
        };
        let (mut house_kind, mut house_dist, mut house_osm) = (None, None, None);
        let mut house_street = StrRef::EMPTY;
        if let Some((k, h)) = house {
            house_kind = Some(k);
            house_dist = Some(h.dist);
            match k {
                MatchKind::Address => {
                    let ad = &addrs[h.id as usize];
                    house_osm = Some((
                        OsmType::from_u8(ad.osm_type).unwrap_or(OsmType::Node),
                        ad.osm_id,
                    ));
                    a.house_number = self.str(ad.housenumber).map(Cow::Borrowed);
                    house_street = ad.street;
                    if let Some(pc) = self.str(ad.postcode) {
                        a.postcode = Some(pc);
                    }
                    if street.is_none() && ad.street.is_empty() {
                        // addr:place addresses name the settlement instead.
                        if let Some(p) = self.str(ad.place) {
                            a.locality = Some(p);
                            boundary = None;
                        }
                    }
                    if a.locality.is_none() {
                        a.locality = self.str(ad.city);
                    }
                }
                _ => {
                    let it = &interps[h.id as usize];
                    house_osm = Some((OsmType::Way, it.osm_id));
                    a.house_number = Some(Cow::Owned(interpolate(it, h.t).to_string()));
                    house_street = it.street;
                }
            }
        }

        let (mut kind, mut dist, mut osm) = match street {
            Some((b, _)) => {
                let way = &ways[b.id as usize];
                a.street = self.name(way.name, q.lang);
                a.road_class = Some(RoadClass::from_u8(way.class).as_str());
                match house_kind {
                    Some(k) => (k, Some(b.dist), house_osm),
                    None => (
                        MatchKind::Street,
                        Some(b.dist),
                        Some((OsmType::Way, way.osm_id)),
                    ),
                }
            }
            None => match house_kind {
                Some(k) => {
                    a.street = self.str(house_street);
                    (k, house_dist, house_osm)
                }
                None => (MatchKind::Place, Some(0.0), locality_area),
            },
        };

        // Only a city reaches further than a town. That far out, its name
        // alone does not say where the point is.
        let mut far_city = None;
        if a.locality.is_none()
            && let Some((d, p)) = self.place_near(&f, PlaceKind::is_locality)
        {
            far_city = (d > PlaceKind::Town.radius_m()).then_some(p.name);
            a.locality = self.name(p.name, q.lang);
            if kind == MatchKind::Place {
                dist = Some(d);
                osm = Some((OsmType::Node, p.osm_id));
            }
        }
        if a.suburb.is_none()
            && let Some((_, p)) = self.place_near(&f, |k| !k.is_locality())
        {
            a.suburb = self.name(p.name, q.lang);
        }
        // The other sources fill gaps and never replace a name that OSM has.
        // A boundary is broad unless the centre of a town is near. The search is
        // needed only when a source has the case.
        let no_centre = |_: &NameId| {
            let sources = &self.meta().extra;
            let town = |p: &Place| p.kind <= PlaceKind::Town as u8;
            sources
                .iter()
                .any(|e| e.use_when.contains(&UseWhen::InsideBoundary))
                && self
                    .nearest_place(&f, OSM, PlaceKind::Town.radius_m(), town)
                    .is_none()
        };
        let case = if a.locality.is_none() {
            Some((UseWhen::NoPlace, None))
        } else if a.suburb.is_some() {
            None
        } else if far_city.is_some() {
            Some((UseWhen::FarFromCity, far_city))
        } else {
            let broad = boundary.filter(no_centre);
            broad.map(|_| (UseWhen::InsideBoundary, broad))
        };
        let mut other = None;
        let mut distance_to = DistanceTo::Locality;
        if let Some((case, locality)) = case
            && let Some(found) =
                self.extra_place(&f, case, locality, a.country_code, &outlines, q.lang)
        {
            match case {
                UseWhen::NoPlace => a.locality = Some(found.name),
                UseWhen::FarFromCity | UseWhen::InsideBoundary => {
                    a.suburb = Some(found.name);
                    distance_to = DistanceTo::Suburb;
                }
            }
            if kind == MatchKind::Place {
                dist = Some(found.dist);
                osm = (found.dataset == OSM).then_some((OsmType::Node, found.id));
                other = Some(found);
            }
        }
        if kind == MatchKind::Place && a.locality.is_none() {
            (kind, dist, osm) = match finest {
                Some(_) if a.country.is_some() => (MatchKind::Admin, Some(0.0), finest),
                _ => (MatchKind::None, None, None),
            };
        }
        if a.postcode.is_none() && kind != MatchKind::None {
            a.postcode = self
                .extra(&f, None, a.country_code, &outlines, None, |_| true)
                .map(|e| e.name);
        }
        let mut source = self.source(osm);
        if let Some(e) = other.filter(|e| e.dataset != OSM) {
            source.dataset = Some(&self.meta().extra[e.dataset as usize - 1].name);
            // Some records have no code: 0.
            source.dataset_id = (e.id != 0).then_some(e.id);
        }
        let mut answer = self.finish(kind, dist, a, source);
        answer.distance_to = (kind == MatchKind::Place).then_some(distance_to);
        if nearest {
            answer.house_distance_m = house_dist.map(|d| (d * 10.0).round() / 10.0);
        }
        if kind != MatchKind::None {
            answer.landmark = self.landmark(&f, q, answer.address.village());
        }
        answer
    }

    fn finish<'a>(
        &'a self,
        kind: MatchKind,
        dist: Option<f64>,
        a: Address<'a>,
        source: Source<'a>,
    ) -> Answer<'a> {
        let mut parts: Vec<String> = Vec::new();
        match (&a.street, &a.house_number) {
            (Some(s), Some(h)) => parts.push(format!("{s} {h}")),
            (Some(s), None) => parts.push(s.to_string()),
            (None, Some(h)) => parts.push(h.to_string()),
            _ => {}
        }
        for p in [
            a.suburb, a.locality, a.district, a.state, a.postcode, a.country,
        ]
        .into_iter()
        .flatten()
        {
            if !parts.iter().any(|x| x == p) {
                parts.push(p.to_string());
            }
        }
        Answer {
            kind,
            distance_m: dist.map(|d| (d * 10.0).round() / 10.0),
            display: parts.join(", "),
            distance_to: None,
            house_distance_m: None,
            address: a,
            source,
            landmark: None,
        }
    }

    /// Language index for a code such as "de", or `None` for the default name.
    pub fn lang_index(&self, code: &str) -> Option<u32> {
        self.meta()
            .settings
            .langs
            .iter()
            .position(|l| l == code)
            .map(|i| i as u32)
    }
}

/// House number at fraction `t` of an interpolation way, on the way's
/// parity grid, for ascending and descending ranges.
pub fn interpolate(it: &Interp, t: f64) -> u32 {
    let (s, e, step) = (it.start as i64, it.end as i64, it.step.max(1) as i64);
    let span = e - s;
    let raw = span as f64 * t.clamp(0.0, 1.0);
    let k = (raw / step as f64).round() as i64 * step;
    let n = s + k.clamp(span.min(0), span.max(0));
    n.max(1) as u32
}

/// Degrees to fixed-point, for tests and callers.
pub fn deg(v: f64) -> i32 {
    (v * SCALE).round() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn it(start: u32, end: u32, step: u32) -> Interp {
        Interp {
            node_off: 0,
            n: 2,
            start,
            end,
            step,
            street: StrRef::EMPTY,
            osm_id: 0,
        }
    }

    #[test]
    fn interpolation_both_directions() {
        assert_eq!(interpolate(&it(2, 20, 2), 0.5), 12);
        assert_eq!(interpolate(&it(20, 2, 2), 0.5), 10);
        assert_eq!(interpolate(&it(20, 2, 2), 0.0), 20);
        assert_eq!(interpolate(&it(20, 2, 2), 1.0), 2);
        assert_eq!(interpolate(&it(1, 9, 2), 0.3), 3);
        assert_eq!(interpolate(&it(9, 1, 2), 0.3), 7);
        assert_eq!(interpolate(&it(1, 10, 1), 0.5), 6);
    }

    use crate::format::{BuildSettings, IndexWriter, LandmarkClass, LandmarkCredit, LandmarkMeta};

    /// Metres to 1e-7 degree units of latitude.
    const M: i32 = 90;

    /// A small world near 43N 76E: one road along the parallel, houses on
    /// it and on another street, a place node, and a country and a city
    /// area that cover the whole test grid cell.
    fn world(dir: &Path) -> Index {
        world_with(dir, |_, _, _| {})
    }

    /// The same world after `change` edits its places and areas. `change` also
    /// gets a function that stores a name.
    fn world_with(
        dir: &Path,
        change: impl FnOnce(&mut Vec<Place>, &mut Vec<Area>, &mut dyn FnMut(&str) -> NameId),
    ) -> Index {
        try_world(dir, vec![outlines(), points()], change).unwrap()
    }

    /// Source 1 of `world_with`.
    fn outlines() -> ExtraSource {
        ExtraSource {
            name: "outlines".into(),
            fills: Fills::Place,
            country: None,
            use_when: vec![UseWhen::NoPlace, UseWhen::FarFromCity],
            max_distance_m: 2_000.0,
            attribution: None,
        }
    }

    /// Source 2 of `world_with`.
    fn points() -> ExtraSource {
        ExtraSource {
            name: "points".into(),
            ..outlines()
        }
    }

    fn try_world(
        dir: &Path,
        extra: Vec<ExtraSource>,
        change: impl FnOnce(&mut Vec<Place>, &mut Vec<Area>, &mut dyn FnMut(&str) -> NameId),
    ) -> Result<Index, FormatError> {
        full_world(dir, extra, None, change)
    }

    /// Metres north, name, class, dataset and flags.
    type TestLandmark = (i32, &'static str, u8, u8, u8);

    fn full_world(
        dir: &Path,
        extra: Vec<ExtraSource>,
        landmarks: Option<(LandmarkMeta, &[TestLandmark])>,
        change: impl FnOnce(&mut Vec<Place>, &mut Vec<Area>, &mut dyn FnMut(&str) -> NameId),
    ) -> Result<Index, FormatError> {
        let (lat0, lon0) = (deg(43.0), deg(76.0));
        let at = |north_m: i32, east: i32| Point {
            lat: lat0 + north_m * M,
            lon: lon0 + east,
        };
        let mut strings = StringTable::default();
        let mut names = NameTable::default();
        // langs: 0 = en, 1 = ru. The road's `name` is Kazakh; houses use the Russian name.
        let road = names.add(
            strings.add("Абай көшесі"),
            &[(1, strings.add("улица Абая"))],
        );
        let country = names.add(strings.add("Қазақстан"), &[(0, strings.add("Kazakhstan"))]);
        let city = names.add(strings.add("Алматы"), &[(0, strings.add("Almaty"))]);
        let village = names.add(strings.add("Ауыл"), &[]);

        let cross = names.add(strings.add("Тест"), &[]);
        // Way 0 runs east (bearing 90) and crosses way 1, which runs north (bearing 0) about
        // 244 m east of the origin.
        let nodes = vec![at(0, 0), at(0, 40_000), at(-500, 30_000), at(500, 30_000)];
        let way = |name, maxspeed, osm_id| Way {
            name,
            class: RoadClass::Residential as u8,
            _pad: [0; 3],
            maxspeed,
            oneway: 0,
            _pad2: [0; 5],
            osm_id,
        };
        let ways = [way(road, 60, 500), way(cross, 0, 501)];
        let pieces = [
            Piece {
                node_off: 0,
                way: 0,
                n: 2,
            },
            Piece {
                node_off: 2,
                way: 1,
                n: 2,
            },
        ];
        let mut addr = |pt, hn: &str, street: &str, id| Addr {
            pt,
            housenumber: strings.add(hn),
            street: strings.add(street),
            place: StrRef::EMPTY,
            postcode: StrRef::EMPTY,
            city: StrRef::EMPTY,
            osm_id: id,
            osm_type: OsmType::Node as u8,
            _pad: [0; 7],
        };
        let addrs = [
            addr(at(15, 10_000), "10", "улица Абая", 1001),
            addr(at(-4, 15_000), "5", "Other", 1002),
            addr(at(20, 20_000), "12", "Улица Абая", 1003),
        ];
        let mut places = vec![Place {
            pt: at(2_000, 0),
            name: village,
            kind: PlaceKind::Village as u8,
            dataset: OSM,
            _pad: [0; 2],
            osm_id: 700,
        }];
        let area = |name, level, cc: &[u8; 2], km2, id| Area {
            name,
            kind: AreaKind::Admin as u8,
            level,
            country: *cc,
            postcode: StrRef::EMPTY,
            km2,
            osm_id: id,
            osm_type: OsmType::Relation as u8,
            dataset: OSM,
            _pad: [0; 6],
        };
        let mut areas = vec![
            area(country, 2, b"KZ", 2.7e6, 1),
            area(city, 8, &[0, 0], 680.0, 2),
        ];
        change(&mut places, &mut areas, &mut |s| {
            names.add(strings.add(s), &[])
        });

        let settings = BuildSettings {
            street_cell: 50_000,
            // One admin cell covers the whole test area.
            admin_cell: 100_000_000,
            langs: vec!["en".into(), "ru".into()],
        };
        let sg = GridSpec {
            size: settings.street_cell,
        };
        let ag = GridSpec {
            size: settings.admin_cell,
        };
        let mut g = GridBuilder::default();
        for (i, p) in pieces.iter().enumerate() {
            let (a, b) = (nodes[p.node_off as usize], nodes[p.node_off as usize + 1]);
            let sw = Point {
                lat: a.lat.min(b.lat),
                lon: a.lon.min(b.lon),
            };
            let ne = Point {
                lat: a.lat.max(b.lat),
                lon: a.lon.max(b.lon),
            };
            for (r, c) in sg.cells_in_box(sw, ne) {
                g.insert(GridSpec::key(r, c), i as u32);
            }
        }
        let (piece_grid, piece_ids) = g.finish();
        let mut g = GridBuilder::default();
        for (i, a) in addrs.iter().enumerate() {
            g.insert(sg.key_of(a.pt), i as u32);
        }
        let (addr_grid, addr_ids) = g.finish();
        let mut g = GridBuilder::default();
        for (i, p) in places.iter().enumerate() {
            g.insert(ag.key_of(p.pt), i as u32);
        }
        let (place_grid, place_ids) = g.finish();
        let cell = |area| AreaCell {
            area,
            center_inside: 1,
            edge_off: 0,
            edge_n: 0,
            _pad: 0,
        };
        let area_cells: Vec<AreaCell> = (0..areas.len() as u32).map(cell).collect();
        let area_grid = [GridCell {
            key: ag.key_of(at(0, 0)),
            off: 0,
            n: areas.len() as u32,
            _pad: 0,
        }];

        let path = dir.join("w.wpi");
        let mut w = IndexWriter::create(&path).unwrap();
        let landmarks = landmarks.map(|(meta, list)| {
            let mut g = GridBuilder::default();
            let mut records = Vec::new();
            for (i, &(north_m, name, class, dataset, flags)) in list.iter().enumerate() {
                let pt = at(north_m, 0);
                g.insert(ag.key_of(pt), i as u32);
                records.push(Landmark {
                    pt,
                    name: names.add(strings.add(name), &[]),
                    class,
                    dataset,
                    flags,
                    _pad: 0,
                });
            }
            let (grid, ids) = g.finish();
            w.add(sec::LANDMARKS, &records).unwrap();
            w.add(sec::LANDMARK_GRID, &grid).unwrap();
            w.add(sec::LANDMARK_IDS, &ids).unwrap();
            meta
        });
        w.add(sec::NODES, &nodes).unwrap();
        w.add(sec::WAYS, &ways).unwrap();
        w.add(sec::PIECES, &pieces).unwrap();
        w.add(sec::PIECE_GRID, &piece_grid).unwrap();
        w.add(sec::PIECE_IDS, &piece_ids).unwrap();
        w.add(sec::ADDRS, &addrs).unwrap();
        w.add(sec::ADDR_GRID, &addr_grid).unwrap();
        w.add(sec::ADDR_IDS, &addr_ids).unwrap();
        w.add::<Interp>(sec::INTERPS, &[]).unwrap();
        w.add::<GridCell>(sec::INTERP_GRID, &[]).unwrap();
        w.add::<u32>(sec::INTERP_IDS, &[]).unwrap();
        w.add(sec::PLACES, &places).unwrap();
        w.add(sec::PLACE_GRID, &place_grid).unwrap();
        w.add(sec::PLACE_IDS, &place_ids).unwrap();
        w.add(sec::AREAS, &areas).unwrap();
        w.add::<Point>(sec::AREA_POINTS, &[]).unwrap();
        w.add::<u64>(sec::AREA_EDGES, &[]).unwrap();
        w.add(sec::AREA_CELLS, &area_cells).unwrap();
        w.add(sec::AREA_GRID, &area_grid).unwrap();
        w.add(sec::NAMES, &names.names).unwrap();
        w.add(sec::NAME_ALTS, &names.alts).unwrap();
        w.add_bytes(sec::STRINGS, &strings.into_bytes()).unwrap();
        w.finish(Meta {
            data_date: Some("2026-11-08T21:21:00Z".into()),
            extra,
            landmarks,
            settings,
            ..Default::default()
        })
        .unwrap();
        Index::open(&path)
    }

    fn query(idx: &Index, north_m: i32, east: i32) -> Query {
        Query {
            pt: Point {
                lat: deg(43.0) + north_m * M,
                lon: deg(76.0) + east,
            },
            radius_m: DEFAULT_RADIUS_M,
            lang: idx.lang_index("en"),
            admin_only: false,
            street_rule: StreetRule::Hybrid,
            house_match: HouseMatch::Exact,
            landmarks: 0,
        }
    }

    /// The world with landmarks of the classes fuel (0), and hospital with a
    /// long (1) and a short distance (2). Dataset 1 is "facilities".
    fn landmarks(
        dir: &Path,
        list: &[TestLandmark],
        change: impl FnOnce(&mut Vec<Place>, &mut Vec<Area>, &mut dyn FnMut(&str) -> NameId),
    ) -> Index {
        let class = |name: &str, max_distance_m| LandmarkClass {
            name: name.into(),
            max_distance_m,
        };
        let meta = LandmarkMeta {
            classes: vec![
                class("fuel", 500.0),
                class("hospital", 1_000.0),
                class("hospital", 300.0),
            ],
            sources: vec![LandmarkCredit {
                name: "facilities".into(),
                attribution: None,
            }],
        };
        full_world(dir, vec![], Some((meta, list)), change).unwrap()
    }

    /// The name of the landmark in the answer for a point.
    fn landmark_at(idx: &Index, north_m: i32, landmarks: u64) -> Option<String> {
        let q = Query {
            landmarks,
            ..query(idx, north_m, 0)
        };
        idx.lookup(&q).landmark.map(|l| l.name.to_string())
    }

    #[test]
    fn wp_25_4_the_nearest_landmark_within_the_limit_of_its_class() {
        let dir = tempfile::tempdir().unwrap();
        let far = -2_000_000;
        let list = [
            (400, "Pump", 0, 1, 0),
            (-350, "Small hospital", 2, 0, 0),
            (-900, "General hospital", 1, 0, 0),
            (far, "Lost pump", 0, 0, 0),
        ];
        let idx = landmarks(dir.path(), &list, |_, _, _| {});
        let at = |north_m, asked| landmark_at(&idx, north_m, asked);
        let (fuel, hospital, all) = (0b001, 0b110, u64::MAX);
        assert_eq!(at(0, all).as_deref(), Some("Pump"));
        // The small one is nearer, but 350 m is too far for its class.
        assert_eq!(at(0, hospital).as_deref(), Some("General hospital"));
        assert_eq!(at(-100, all).as_deref(), Some("Small hospital"));
        assert_eq!(at(-100, 0b010).as_deref(), Some("General hospital"));
        assert_eq!(at(-200, fuel), None);
        assert_eq!(at(950, all), None);

        // Only the new field differs, and it is not there when nobody asks.
        let q = query(&idx, 0, 0);
        let without = serde_json::to_value(idx.lookup(&q)).unwrap();
        assert!(without.get("landmark").is_none());
        let asked = Query {
            landmarks: all,
            ..q
        };
        let mut with = serde_json::to_value(idx.lookup(&asked)).unwrap();
        let landmark = with.as_object_mut().unwrap().remove("landmark").unwrap();
        assert_eq!(with, without);
        let distance_m = landmark["distance_m"].as_f64().unwrap();
        assert!((distance_m - 400.3).abs() < 0.2, "{distance_m}");
        assert_eq!(
            landmark,
            serde_json::json!({
                "name": "Pump",
                "class": "fuel",
                "distance_m": distance_m,
                "dataset": "facilities",
            })
        );
        let areas_only = Query {
            admin_only: true,
            ..asked
        };
        assert_eq!(idx.lookup(&areas_only).landmark, None);
        // No address, so no landmark.
        let nowhere = Query {
            landmarks: all,
            ..query(&idx, far, 0)
        };
        let a = idx.lookup(&nowhere);
        assert_eq!((a.kind, a.landmark), (MatchKind::None, None));

        let old = tempfile::tempdir().unwrap();
        assert_eq!(landmark_at(&world(old.path()), 0, all), None);
    }

    #[test]
    fn wp_25_5_a_general_name_counts_in_its_own_village_only() {
        // Two parts of the city, 1 km from each other.
        let villages =
            |places: &mut Vec<Place>, _: &mut Vec<Area>, name: &mut dyn FnMut(&str) -> NameId| {
                for (north_m, text) in [(5_000, "South"), (6_000, "North")] {
                    let mut pt = places[0].pt;
                    pt.lat = deg(43.0) + north_m * M;
                    places.push(Place {
                        pt,
                        name: name(text),
                        kind: PlaceKind::Neighbourhood as u8,
                        ..places[0]
                    });
                }
            };
        let ask = |list: &[TestLandmark], north_m| {
            let dir = tempfile::tempdir().unwrap();
            let idx = landmarks(dir.path(), list, villages);
            landmark_at(&idx, north_m, u64::MAX)
        };
        let general = |north_m| (north_m, "Hospital", 1, 0, GENERAL_NAME);
        // 5,350 is in South, 5,600 in North.
        assert_eq!(ask(&[general(5_600)], 5_350), None);
        assert_eq!(ask(&[general(5_600)], 5_650).as_deref(), Some("Hospital"));
        assert_eq!(ask(&[general(5_050)], 5_350).as_deref(), Some("Hospital"));
        // A name of its own counts everywhere, also behind a general one.
        let own = (5_700, "Example hospital", 1, 0, 0);
        assert_eq!(
            ask(&[general(5_600), own], 5_350).as_deref(),
            Some("Example hospital")
        );
        // At most five villages are compared.
        let mut list: Vec<TestLandmark> = (0..4).map(|i| general(5_600 + i)).collect();
        list.push(general(5_050));
        assert_eq!(ask(&list, 5_350).as_deref(), Some("Hospital"));
        list.push(general(5_590));
        assert_eq!(ask(&list, 5_350), None);
        list.push((5_000, "Example hospital", 1, 0, 0));
        assert_eq!(ask(&list, 5_350).as_deref(), Some("Example hospital"));
    }

    #[test]
    fn wp_25_8_damaged_landmarks_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let list = [(400, "Pump", 0, 1, 0), (-350, "Hospital", 2, 0, 0)];
        drop(landmarks(dir.path(), &list, |_, _, _| {}));
        let good = std::fs::read(dir.path().join("w.wpi")).unwrap();
        let sections = {
            let file = IndexFile::open(dir.path().join("w.wpi")).unwrap();
            file.meta().sections.clone()
        };
        let path = dir.path().join("damaged.wpi");
        let opens = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            Index::open(&path).is_ok()
        };
        assert!(opens(&good));
        // Section, position in its first record, and the bytes to put there.
        let max = [0xff_u8; 8];
        for (name, at, bytes) in [
            (sec::LANDMARKS, 0, &i32::MAX.to_le_bytes()[..]),
            (sec::LANDMARKS, 8, &max[..4]),
            (sec::LANDMARKS, 12, &[3][..]),
            (sec::LANDMARKS, 13, &[2][..]),
            (sec::LANDMARK_IDS, 0, &[2][..]),
            (sec::LANDMARK_GRID, 8, &max[..]),
            (sec::LANDMARK_GRID, 16, &max[..4]),
        ] {
            let section = sections.iter().find(|s| s.name == name).unwrap();
            let start = section.offset as usize + at;
            let mut bad = good.clone();
            bad[start..start + bytes.len()].copy_from_slice(bytes);
            assert!(!opens(&bad), "{name} at {at}");
        }
        // The same in the metadata. The length stays.
        for (from, to) in [
            ("\"landmark_ids\"", "\"landmark_idz\""),
            ("\"max_distance_m\":500.0", "\"max_distance_m\":-50.0"),
            ("\"max_distance_m\":300.0", "\"max_distance_m\":3e300"),
        ] {
            let find = |w: &[u8]| w == from.as_bytes();
            let start = good.windows(from.len()).position(find).unwrap();
            let mut bad = good.clone();
            bad[start..start + to.len()].copy_from_slice(to.as_bytes());
            assert!(!opens(&bad), "{to}");
        }
    }

    #[test]
    fn house_on_road_matches_by_translated_street_name() {
        let dir = tempfile::tempdir().unwrap();
        let idx = world(dir.path());
        // 5 m from the road, 10 m from house 10: the road names the street,
        // and house 10 is on it under its Russian name.
        let a = idx.lookup(&query(&idx, 5, 10_000));
        assert_eq!(a.kind, MatchKind::Address);
        assert_eq!(a.address.street, Some("Абай көшесі"));
        assert_eq!(a.address.house_number.as_deref(), Some("10"));
        assert_eq!(a.address.locality, Some("Almaty"));
        assert_eq!(a.address.country, Some("Kazakhstan"));
        assert_eq!(a.address.country_code, Some("KZ"));
        assert_eq!(
            a.source,
            Source {
                osm_type: Some("node"),
                osm_id: Some(1001),
                dataset: None,
                dataset_id: None,
                data_date: Some("2026-11-08T21:21:00Z"),
            }
        );
    }

    #[test]
    fn nearest_house_ignores_case_of_the_street_name() {
        let dir = tempfile::tempdir().unwrap();
        let idx = world(dir.path());
        // House 12 is `Улица Абая` and the road is `улица Абая`: the exact rule
        // skips it and takes house 10, 65 m away. `Nearest` takes house 12.
        let q = query(&idx, 5, 18_000);
        let exact = idx.lookup(&q);
        assert_eq!(exact.address.house_number.as_deref(), Some("10"));
        assert_eq!(exact.house_distance_m, None);
        let near = idx.lookup(&Query {
            house_match: HouseMatch::Nearest,
            ..q
        });
        assert_eq!(near.address.street, Some("Абай көшесі"));
        assert_eq!(near.address.house_number.as_deref(), Some("12"));
        assert_eq!(near.source.osm_id, Some(1003));
        let d = near.house_distance_m.unwrap();
        assert!(d > 10.0 && d < 40.0, "{d}");
        // The street distance is the road's, not the house's.
        assert_eq!(near.distance_m, exact.distance_m);
    }

    #[test]
    fn street_rule_decides_between_road_and_closer_house() {
        let dir = tempfile::tempdir().unwrap();
        let idx = world(dir.path());
        // 1 m from house 5 on another street, 3 m from the road.
        let mut q = query(&idx, -3, 15_000);
        let a = idx.lookup(&q);
        assert_eq!(a.kind, MatchKind::Address);
        assert_eq!(a.address.street, Some("Other"));
        assert_eq!(a.address.house_number.as_deref(), Some("5"));

        q.street_rule = StreetRule::Road;
        let a = idx.lookup(&q);
        assert_eq!(a.address.street, Some("Абай көшесі"));
        assert_eq!(a.address.house_number.as_deref(), Some("10"));
    }

    #[test]
    fn far_from_roads_falls_back_to_area_with_source() {
        let dir = tempfile::tempdir().unwrap();
        let idx = world(dir.path());
        let a = idx.lookup(&query(&idx, 1_500, 0));
        assert_eq!(a.kind, MatchKind::Place);
        assert_eq!(a.distance_m, Some(0.0));
        assert_eq!(a.address.street, None);
        assert_eq!(a.address.locality, Some("Almaty"));
        assert_eq!(a.address.suburb, None);
        assert_eq!(a.source.osm_type, Some("relation"));
        assert_eq!(a.source.osm_id, Some(2));
    }

    #[test]
    fn admin_only_skips_streets() {
        let dir = tempfile::tempdir().unwrap();
        let idx = world(dir.path());
        let mut q = query(&idx, 5, 10_000);
        q.admin_only = true;
        q.lang = None;
        let a = idx.lookup(&q);
        assert_eq!(a.kind, MatchKind::Admin);
        assert_eq!(a.address.street, None);
        assert_eq!(a.address.locality, Some("Алматы"));
        assert_eq!(a.source.osm_id, Some(2));
        assert_eq!(a.display, "Алматы, Қазақстан");
    }

    #[test]
    fn snap_reports_road_and_source() {
        let dir = tempfile::tempdir().unwrap();
        let idx = world(dir.path());
        let q = query(&idx, 20, 5_000);
        let s = idx.snap(q.pt, 50.0, q.lang, true, None).unwrap();
        assert!((s.distance_m - 20.0).abs() < 0.5, "{}", s.distance_m);
        assert_eq!(s.bearing_deg, 90);
        assert_eq!(s.road.maxspeed_kmh, Some(60));
        assert_eq!(s.source.osm_type, Some("way"));
        assert_eq!(s.source.osm_id, Some(500));
        assert!(idx.snap(q.pt, 10.0, None, true, None).is_none());
    }

    #[test]
    fn heading_picks_the_road_driven_along() {
        let dir = tempfile::tempdir().unwrap();
        let idx = world(dir.path());
        // 20 m north of the east road, about 24 m west of the north road.
        let pt = query(&idx, 20, 27_000).pt;
        let snap = |bearing: Option<f64>, tol: f64| {
            let h = bearing.map(|b| Heading {
                bearing_deg: b,
                tol_deg: tol,
            });
            idx.snap(pt, 100.0, None, true, h)
                .map(|s| (s.road.osm_way_id, s.bearing_deg))
        };
        // Without a heading the nearer road wins.
        assert_eq!(snap(None, 45.0), Some((500, 90)));
        // Heading north or south: the farther north road, in the travel direction.
        assert_eq!(snap(Some(10.0), 45.0), Some((501, 0)));
        assert_eq!(snap(Some(185.0), 45.0), Some((501, 180)));
        // Heading west matches the east road driven the other way.
        assert_eq!(snap(Some(265.0), 45.0), Some((500, 270)));
        // No road runs north-east within 20 degrees.
        assert_eq!(snap(Some(45.0), 20.0), None);
    }

    #[test]
    fn display_lists_each_part_once() {
        let dir = tempfile::tempdir().unwrap();
        let idx = world(dir.path());
        let a = Address {
            street: Some("X"),
            locality: Some("Астана"),
            district: Some("Алматы ауданы"),
            state: Some("Астана"),
            country: Some("KZ"),
            ..Default::default()
        };
        let ans = idx.finish(MatchKind::Address, Some(0.0), a, Source::default());
        assert_eq!(ans.display.matches("Астана").count(), 1, "{}", ans.display);
    }

    fn outline(name: NameId, level: PlaceKind) -> Area {
        Area {
            name,
            kind: AreaKind::Place as u8,
            level: level as u8,
            country: [0; 2],
            postcode: StrRef::EMPTY,
            km2: 5.0,
            osm_id: 129,
            osm_type: 0,
            dataset: 1,
            _pad: [0; 6],
        }
    }

    #[test]
    fn other_sources_name_a_village_that_osm_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let idx = world_with(dir.path(), |places, areas, name| {
            areas.retain(|a| a.level != 8);
            places[0].name = name("Point");
            places[0].dataset = 2;
            areas.push(outline(name("Outline"), PlaceKind::Village));
        });
        let a = idx.lookup(&query(&idx, 1_000, 0));
        assert_eq!(a.kind, MatchKind::Place);
        assert_eq!(a.address.locality, Some("Outline"));
        assert_eq!(a.distance_m, Some(0.0));
        assert_eq!(a.source.osm_id, None);
        assert_eq!(a.source.dataset, Some("outlines"));
        assert_eq!(a.source.dataset_id, Some(129));
        // On a named road the road still decides the match.
        let a = idx.lookup(&query(&idx, 0, 5_000));
        assert_eq!(a.address.locality, Some("Outline"));
        assert_eq!(a.source.dataset, None);
        assert!(a.source.osm_id.is_some());

        // Outside every outline the nearest point answers, up to 2 km.
        let idx = world_with(dir.path(), |places, areas, name| {
            areas.retain(|a| a.level != 8);
            places[0].name = name("Point");
            places[0].dataset = 2;
        });
        let a = idx.lookup(&query(&idx, 1_000, 0));
        assert_eq!(a.address.locality, Some("Point"));
        assert_eq!(a.source.dataset, Some("points"));
        let a = idx.lookup(&query(&idx, -1_000, 0));
        assert_eq!(a.address.locality, None);
    }

    #[test]
    fn distance_to_names_the_measured_field() {
        use DistanceTo::{Locality, Suburb};
        let dir = tempfile::tempdir().unwrap();
        // The locality comes from a boundary, then from the nearest OSM place.
        let idx = world(dir.path());
        let a = idx.lookup(&query(&idx, -8_000, 0));
        assert_eq!((a.distance_m, a.distance_to), (Some(0.0), Some(Locality)));
        let json = serde_json::to_string(&a).unwrap();
        assert!(json.contains(r#""distance_m":0.0,"distance_to":"locality","#));
        let a = idx.lookup(&query(&idx, 0, 5_000));
        assert_eq!((a.kind, a.distance_to), (MatchKind::Address, None));
        assert!(!serde_json::to_string(&a).unwrap().contains("distance_to"));
        let idx = world_with(dir.path(), |_, areas, _| areas.retain(|a| a.level != 8));
        let a = idx.lookup(&query(&idx, 1_000, 0));
        assert!(a.distance_m > Some(900.0));
        assert_eq!(a.distance_to, Some(Locality));
        // No settlement: the match is the country, or nothing.
        let a = idx.lookup(&query(&idx, -8_000, 0));
        assert_eq!((a.kind, a.distance_to), (MatchKind::Admin, None));
        let idx = world_with(dir.path(), |_, areas, _| areas.clear());
        let a = idx.lookup(&query(&idx, -8_000, 0));
        assert_eq!((a.kind, a.distance_to), (MatchKind::None, None));

        // OSM has a suburb, another source fills the locality.
        let idx = world_with(dir.path(), |places, areas, name| {
            areas.retain(|a| a.level != 8);
            places[0].kind = PlaceKind::Suburb as u8;
            areas.push(outline(name("Outline"), PlaceKind::Village));
        });
        let a = idx.lookup(&query(&idx, 1_000, 0));
        assert_eq!(a.address.suburb, Some("Ауыл"));
        assert_eq!(a.address.locality, Some("Outline"));
        assert_eq!(a.distance_to, Some(Locality));

        // Far from a city, then inside a boundary, a source fills the suburb.
        for boundary in [false, true] {
            let extra = ExtraSource {
                use_when: vec![UseWhen::FarFromCity, UseWhen::InsideBoundary],
                ..outlines()
            };
            let idx = try_world(dir.path(), vec![extra], |places, areas, name| {
                areas.retain(|a| boundary || a.level != 8);
                places[0].kind = PlaceKind::City as u8;
                areas.push(outline(name("Outline"), PlaceKind::Village));
            })
            .unwrap();
            let a = idx.lookup(&query(&idx, -8_000, 0));
            assert_eq!(a.address.suburb, Some("Outline"));
            assert_eq!((a.distance_m, a.distance_to), (Some(0.0), Some(Suburb)));
            // At a house the source still fills the suburb, the match is a house.
            let a = idx.lookup(&query(&idx, 0, 5_000));
            assert_eq!((a.kind, a.distance_to), (MatchKind::Address, None));
        }
    }

    #[test]
    fn osm_settlement_wins_over_other_sources() {
        let dir = tempfile::tempdir().unwrap();
        let idx = world_with(dir.path(), |_, areas, name| {
            areas.retain(|a| a.level != 8);
            areas.push(outline(name("Outline"), PlaceKind::Village));
        });
        let a = idx.lookup(&query(&idx, 1_000, 0));
        assert_eq!(a.address.locality, Some("Ауыл"));
        assert_eq!(a.address.suburb, None);
        assert_eq!(a.source.dataset, None);
    }

    #[test]
    fn far_from_a_city_centre_the_village_becomes_the_suburb() {
        let dir = tempfile::tempdir().unwrap();
        let far_city = |level: PlaceKind| {
            world_with(dir.path(), |places, areas, name| {
                areas.retain(|a| a.level != 8);
                places[0].name = name("City");
                places[0].kind = PlaceKind::City as u8;
                let point = Place {
                    name: name("Point"),
                    kind: PlaceKind::Village as u8,
                    dataset: 2,
                    pt: Point {
                        lat: places[0].pt.lat - 11_000 * M,
                        ..places[0].pt
                    },
                    ..places[0]
                };
                places.push(point);
                areas.push(outline(name("Outline"), level));
            })
        };
        let at = |idx: &Index, north_m| {
            let a = idx.lookup(&query(idx, north_m, 0));
            (
                a.address.locality.map(str::to_string),
                a.address.suburb.map(str::to_string),
            )
        };
        let city = || Some("City".to_string());
        let idx = far_city(PlaceKind::Village);
        assert_eq!(at(&idx, -8_000), (city(), Some("Outline".into())));
        // Near the centre the city's name is enough.
        assert_eq!(at(&idx, -1_000), (city(), None));
        // The outline of a town would only repeat the city.
        let idx = far_city(PlaceKind::Town);
        assert_eq!(at(&idx, -8_000), (city(), Some("Point".into())));
    }

    #[test]
    fn osm_village_in_reach_wins_over_a_point() {
        // The city is 7 km away, the OSM village 1.0 km and the point
        // 0.5 km. The city still ranks first: it reaches 15 km.
        let dir = tempfile::tempdir().unwrap();
        let idx = world_with(dir.path(), |places, areas, name| {
            areas.retain(|a| a.level != 8);
            let base = places[0];
            let mut add = |place: &str, kind: PlaceKind, dataset: u8, north_m: i32, id| {
                places.push(Place {
                    pt: Point {
                        lat: deg(43.0) + north_m * M,
                        ..base.pt
                    },
                    name: name(place),
                    kind: kind as u8,
                    dataset,
                    osm_id: id,
                    ..base
                });
            };
            add("City", PlaceKind::City, OSM, -1_000, 1);
            add("Near", PlaceKind::Village, OSM, -9_000, 2);
            add("Point", PlaceKind::Village, 2, -8_500, 3);
            places.remove(0);
        });
        let a = idx.lookup(&query(&idx, -8_000, 0));
        assert_eq!(a.address.locality, Some("City"));
        assert_eq!(a.address.suburb, Some("Near"));
        assert_eq!(a.source.osm_id, Some(2));
        assert_eq!(a.source.dataset, None);
    }

    #[test]
    fn the_settings_decide_which_source_answers() {
        let dir = tempfile::tempdir().unwrap();
        let world = |extra: Vec<ExtraSource>| {
            try_world(dir.path(), extra, |places, areas, name| {
                areas.retain(|a| a.level != 8);
                places[0].name = name("Point");
                places[0].dataset = 2;
                areas.push(outline(name("Outline"), PlaceKind::Village));
            })
            .unwrap()
        };
        let locality = |idx: &Index, north_m| {
            let a = idx.lookup(&query(idx, north_m, 0));
            a.address.locality.map(str::to_string)
        };
        // A source without the case is not asked.
        let far_only = ExtraSource {
            use_when: vec![UseWhen::FarFromCity],
            ..outlines()
        };
        let idx = world(vec![far_only.clone(), points()]);
        assert_eq!(locality(&idx, 1_000).as_deref(), Some("Point"));
        // The point is 3 km away: only a longer distance reaches it.
        assert_eq!(locality(&idx, -1_000), None);
        let far_reach = ExtraSource {
            max_distance_m: 5_000.0,
            ..points()
        };
        let idx = world(vec![far_only, far_reach]);
        assert_eq!(locality(&idx, -1_000).as_deref(), Some("Point"));
    }

    #[test]
    fn a_nearer_village_named_like_the_locality_wins() {
        // Metres from the point to the village with the locality's own name and
        // to the village Bar of source 2. The own one is from OSM or source 2.
        let dir = tempfile::tempdir().unwrap();
        for boundary in [true, false] {
            for (own, dataset, bar, suburb) in [
                (100, OSM, 1_900, None),
                (100, 2, 1_900, None),
                (1_900, OSM, 100, Some("Bar")),
                (1_900, 2, 100, Some("Bar")),
            ] {
                let rules = |e| ExtraSource {
                    use_when: vec![UseWhen::FarFromCity, UseWhen::InsideBoundary],
                    ..e
                };
                let extra = vec![rules(outlines()), rules(points())];
                let idx = try_world(dir.path(), extra, |places, areas, name| {
                    let base = places[0];
                    let mut add = |place: &str, kind: PlaceKind, dataset, north_m| {
                        places.push(Place {
                            pt: Point {
                                lat: deg(43.0) + north_m * M,
                                ..base.pt
                            },
                            name: name(place),
                            kind: kind as u8,
                            dataset,
                            ..base
                        });
                    };
                    if !boundary {
                        areas.retain(|a| a.level != 8);
                        add("Almaty", PlaceKind::City, OSM, 0);
                    }
                    add("Almaty", PlaceKind::Village, dataset, -8_000 - own);
                    add("Bar", PlaceKind::Village, 2, -8_000 + bar);
                })
                .unwrap();
                let a = idx.lookup(&query(&idx, -8_000, 0));
                assert_eq!(a.address.locality, Some("Almaty"));
                assert_eq!(a.address.suburb, suburb, "{boundary} {own} {dataset}");
            }
        }
    }

    #[test]
    fn a_name_equal_to_the_city_is_no_suburb() {
        let dir = tempfile::tempdir().unwrap();
        let idx = world_with(dir.path(), |places, areas, name| {
            areas.retain(|a| a.level != 8);
            places[0].name = name("City");
            places[0].kind = PlaceKind::City as u8;
            areas.push(outline(name("CITY"), PlaceKind::Village));
        });
        let a = idx.lookup(&query(&idx, -8_000, 0));
        assert_eq!(a.address.locality, Some("City"));
        assert_eq!(a.address.suburb, None);
    }

    #[test]
    fn inside_a_boundary_the_village_becomes_the_suburb() {
        // The boundary Almaty names the locality everywhere. The town centre
        // is 2 km north of the origin, the point of source 2 is 9 km south.
        let dir = tempfile::tempdir().unwrap();
        let world = |cases: &[UseWhen], osm: AreaKind, outline_name: &str, level: PlaceKind| {
            let with = |e: ExtraSource| ExtraSource {
                use_when: cases.to_vec(),
                ..e
            };
            let extra = vec![with(outlines()), with(points())];
            try_world(dir.path(), extra, |places, areas, name| {
                places[0].kind = PlaceKind::Town as u8;
                places.push(Place {
                    pt: Point {
                        lat: deg(43.0) - 9_000 * M,
                        ..places[0].pt
                    },
                    name: name("Point"),
                    kind: PlaceKind::Village as u8,
                    dataset: 2,
                    ..places[0]
                });
                // As a place area, level 3 is a village.
                (areas[1].kind, areas[1].level) = match osm {
                    AreaKind::Place => (osm as u8, PlaceKind::Village as u8),
                    _ => (osm as u8, 8),
                };
                areas.push(outline(name(outline_name), level));
            })
            .unwrap()
        };
        let at = |idx: &Index, north_m| {
            let a = idx.lookup(&query(idx, north_m, 0));
            assert_eq!(a.address.locality, Some("Almaty"));
            (a.address.suburb.map(str::to_string), a.source.dataset_id)
        };
        let rule = [UseWhen::InsideBoundary];
        let idx = world(&rule, AreaKind::Admin, "Outline", PlaceKind::Village);
        assert_eq!(at(&idx, -8_000), (Some("Outline".into()), Some(129)));
        // Within 5 km of the town centre the boundary's name is enough.
        assert_eq!(at(&idx, -2_000), (None, None));
        // The outline of a town adds nothing: the point of the next source
        // answers.
        let idx = world(&rule, AreaKind::Admin, "Outline", PlaceKind::Town);
        assert_eq!(at(&idx, -8_000).0.as_deref(), Some("Point"));
        // An outline of the same name holds the point, the other village is
        // 1 km away.
        let idx = world(&rule, AreaKind::Admin, "ALMATY", PlaceKind::Village);
        assert_eq!(at(&idx, -8_000), (None, None));
        // The boundary of a village is exact enough.
        let idx = world(&rule, AreaKind::Place, "Outline", PlaceKind::Village);
        assert_eq!(at(&idx, -8_000), (None, None));
        // Without the case nothing changes.
        let others = [UseWhen::NoPlace, UseWhen::FarFromCity];
        let idx = world(&others, AreaKind::Admin, "Outline", PlaceKind::Village);
        assert_eq!(at(&idx, -8_000), (None, None));
    }

    #[test]
    fn a_postcode_source_fills_only_a_missing_postcode() {
        let dir = tempfile::tempdir().unwrap();
        let codes = ExtraSource {
            name: "codes".into(),
            fills: Fills::Postcode,
            use_when: vec![],
            ..outlines()
        };
        let world = |osm: bool| {
            try_world(dir.path(), vec![codes.clone()], |places, areas, name| {
                places.push(Place {
                    name: name("010000"),
                    kind: PlaceKind::Postcode as u8,
                    dataset: 1,
                    ..places[0]
                });
                if osm {
                    // The postcode of an OSM area: any stored string will do.
                    areas[1].postcode = StrRef { off: 0, len: 2 };
                }
            })
            .unwrap()
        };
        let idx = world(false);
        let a = idx.lookup(&query(&idx, 1_000, 0));
        assert_eq!(a.address.postcode, Some("010000"));
        // The match and its source stay with OSM.
        assert_eq!((a.kind, a.source.dataset), (MatchKind::Place, None));
        assert_eq!(a.source.osm_id, Some(2));
        assert_eq!(a.address.locality, Some("Almaty"));
        let a = idx.lookup(&query(&idx, -1_000, 0));
        assert_eq!(a.address.postcode, None);

        let idx = world(true);
        let a = idx.lookup(&query(&idx, 1_000, 0));
        assert_ne!(a.address.postcode, Some("010000"));
        assert!(a.address.postcode.is_some());
    }

    #[test]
    fn a_source_of_another_country_is_not_asked() {
        let dir = tempfile::tempdir().unwrap();
        let codes = |country: &str| ExtraSource {
            name: country.to_lowercase(),
            fills: Fills::Postcode,
            country: Some(country.into()),
            use_when: vec![],
            ..outlines()
        };
        // The Russian point is nearer and its source comes first.
        let world = |country_known: bool| {
            try_world(dir.path(), vec![codes("RU"), codes("KZ")], |p, a, name| {
                for (code, dataset, north_m) in [("RU-1", 1, 1_100), ("KZ-1", 2, 1_500)] {
                    p.push(Place {
                        pt: Point {
                            lat: deg(43.0) + north_m * M,
                            ..p[0].pt
                        },
                        name: name(code),
                        kind: PlaceKind::Postcode as u8,
                        dataset,
                        ..p[0]
                    });
                }
                if !country_known {
                    a[0].country = [0; 2];
                }
            })
            .unwrap()
        };
        let idx = world(true);
        let a = idx.lookup(&query(&idx, 1_000, 0));
        assert_eq!(a.address.country_code, Some("KZ"));
        assert_eq!(a.address.postcode, Some("KZ-1"));
        // Without a country in OSM the file order decides.
        let idx = world(false);
        let a = idx.lookup(&query(&idx, 1_000, 0));
        assert_eq!(a.address.country_code, None);
        assert_eq!(a.address.postcode, Some("RU-1"));
    }

    #[test]
    fn a_damaged_source_setting_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let both = || vec![outlines(), points()];
        for bad in [3, 255] {
            assert!(try_world(dir.path(), both(), |p, _, _| p[0].dataset = bad).is_err());
            assert!(try_world(dir.path(), both(), |_, a, _| a[0].dataset = bad).is_err());
        }
        assert!(try_world(dir.path(), vec![outlines(); 256], |_, _, _| {}).is_err());
        for max_distance_m in [0.0, -1.0, EXTRA_MAX_DISTANCE_M + 1.0] {
            let e = ExtraSource {
                max_distance_m,
                ..points()
            };
            assert!(try_world(dir.path(), vec![e], |_, _, _| {}).is_err());
        }
        for (country, ok) in [("KZ", true), ("Germany", false), ("kz", false), ("", false)] {
            let e = ExtraSource {
                country: Some(country.into()),
                ..points()
            };
            let idx = try_world(dir.path(), vec![e], |_, _, _| {});
            assert_eq!(idx.is_ok(), ok, "{country}");
        }
    }

    #[test]
    fn heading_tolerance_wraps_around_north() {
        let h = Heading {
            bearing_deg: 350.0,
            tol_deg: 20.0,
        };
        assert_eq!(h.along(5.0), Some(5.0));
        assert_eq!(h.along(185.0), Some(5.0));
        assert_eq!(h.along(40.0), None);
    }
}
