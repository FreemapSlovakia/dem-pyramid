//! Sunrise and sunset over the terrain.
//!
//! Coarse rays across the band the sun crosses low find each crossing roughly;
//! fine rays around those bearings then place it, shared by the days that cross
//! near each other. Positions are Meeus' low-precision series as freemap-v3-react's
//! `sky/astro.ts` has them, so a panorama and a forecast agree.

use anyhow::Result;
use rayon::prelude::*;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use crate::config::Doc;
use crate::panorama::{self, Cancel, Pyramid};

const COARSE: f64 = 1.0;
const FINE: f64 = 0.05;
/// How far past a coarse crossing's bearings the fine rays reach: about where
/// a crossing placed on interpolated coarse rays can really lie.
const MARGIN: f64 = 1.5;
/// Limb altitudes the skyline is asked about: from below a summit's dip to
/// above all but a gorge's horizon. Outside, nothing is said.
const ALT_LOW: f64 = -3.0;
const ALT_HIGH: f64 = 35.0;
const MINUTE_MS: f64 = 60_000.0;
/// Halvings of a minute, to under a second.
const BISECT_STEPS: u32 = 7;
/// Fine rays a request may cast; crossings past it keep the coarse skyline.
const MAX_FINE: usize = 2000;
/// Times the fine rays may be pushed past their edge after a crossing.
const SEAM_ROUNDS: usize = 3;

/// First rise and last set of a day, epoch ms; `None` where there is none or
/// the skyline can't say, which `hidden` tells apart.
#[derive(serde::Serialize)]
pub struct Day {
    pub rise: Option<i64>,
    pub set: Option<i64>,
    /// The sun stays behind the terrain all day.
    pub hidden: bool,
}

pub struct Answer {
    pub eye: f64,
    pub days: Vec<Day>,
    /// The arcs the rays were cast along, `(start, span)` degrees.
    pub arcs: Vec<(f64, f64)>,
}

fn sin(deg: f64) -> f64 {
    deg.to_radians().sin()
}

fn cos(deg: f64) -> f64 {
    deg.to_radians().cos()
}

/// Apparent topocentric bearing, altitude with refraction, and radius, degrees.
pub fn sun_position(time_ms: f64, lat: f64, lon: f64) -> (f64, f64, f64) {
    // Julian centuries since J2000; UT stands in for TT.
    let t = (time_ms / 86_400_000.0 + 2_440_587.5 - 2_451_545.0) / 36_525.0;

    let l0 = 280.46646 + 36000.76983 * t + 0.0003032 * t * t;
    let m = 357.52911 + 35999.05029 * t - 0.0001537 * t * t;
    let c = (1.914602 - 0.004817 * t - 0.000014 * t * t) * sin(m)
        + (0.019993 - 0.000101 * t) * sin(2.0 * m)
        + 0.000289 * sin(3.0 * m);
    let lambda = l0 + c - 0.00569 - 0.00478 * sin(125.04 - 1934.136 * t);

    let e = 23.439291 - 0.0130042 * t + 0.00256 * cos(125.04 - 1934.136 * t);
    let ra = (sin(lambda) * cos(e)).atan2(cos(lambda)).to_degrees();
    let dec = (sin(e) * sin(lambda)).asin().to_degrees();

    let days = t * 36_525.0;
    let gmst = 280.46061837 + 360.98564736629 * days + 0.000387933 * t * t;
    let h = gmst + lon - ra;

    let geocentric = (sin(lat) * sin(dec) + cos(lat) * cos(dec) * cos(h))
        .asin()
        .to_degrees();
    let topocentric = geocentric - (sin(0.00244) * cos(geocentric)).asin().to_degrees();

    let azimuth = (-cos(dec) * sin(h))
        .atan2(sin(dec) * cos(lat) - cos(dec) * cos(h) * sin(lat))
        .to_degrees()
        .rem_euclid(360.0);

    (azimuth, topocentric + refraction(topocentric), 0.2666)
}

fn refraction(h: f64) -> f64 {
    let at = h.max(-1.0);
    1.02 / (at + 10.3 / (at + 5.11)).to_radians().tan() / 60.0
}

/// Rays on a bearing grid, as far as they were cast.
struct Grid {
    step: f64,
    n: i64,
    rays: HashMap<i64, Option<f64>>,
}

impl Grid {
    #[allow(clippy::cast_possible_truncation)]
    fn new(step: f64) -> Self {
        Self {
            step,
            n: (360.0 / step).round() as i64,
            rays: HashMap::new(),
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn index(&self, az: f64) -> (i64, f64) {
        let x = az.rem_euclid(360.0) / self.step;
        let k = x.floor();
        ((k as i64).rem_euclid(self.n), x - k)
    }

    /// The two rays either side of `az`.
    fn around(&self, az: f64) -> [i64; 2] {
        let (k, _) = self.index(az);
        [k, (k + 1) % self.n]
    }

    /// Outer `None`: not cast here. Inner: a ray found no ground.
    fn at(&self, az: f64) -> Option<Option<f64>> {
        let (k, t) = self.index(az);
        let a = *self.rays.get(&k)?;
        let b = *self.rays.get(&((k + 1) % self.n))?;
        Some(a.zip(b).map(|(a, b)| a + (b - a) * t))
    }

    #[allow(clippy::cast_precision_loss)]
    fn cast(
        &mut self,
        root: &Path,
        doc: &Doc,
        at: (f64, f64),
        eye: f64,
        range: f64,
        want: &BTreeSet<i64>,
    ) -> Result<()> {
        let ks: Vec<i64> = want
            .iter()
            .copied()
            .filter(|k| !self.rays.contains_key(k))
            .collect();
        let bearings: Vec<f64> = ks.iter().map(|&k| k as f64 * self.step).collect();
        let alts = panorama::horizon(root, doc, at, eye, range, &bearings)?;
        self.rays.extend(ks.into_iter().zip(alts));
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Sample {
    t: f64,
    az: f64,
    limb: f64,
    visible: Option<bool>,
    /// Read off the fine rays rather than the coarse.
    fine: bool,
}

/// `start`, every minute after it, and `end` itself, so the part-minute at a
/// day's end is read too.
fn minutes(start: f64, end: f64) -> impl Iterator<Item = f64> {
    std::iter::successors(Some(start), move |&t| {
        (t < end).then(|| (t + MINUTE_MS).min(end))
    })
}

struct Crossing {
    t: f64,
    rise: bool,
    /// Bearings of the samples either side.
    az: (f64, f64),
    /// One side read off the fine rays and the other off the coarse: where the
    /// skyline jumps, so the crossing may only be that jump.
    seam: bool,
}

struct Sky<'a> {
    lat: f64,
    lon: f64,
    coarse: &'a Grid,
    fine: Option<&'a Grid>,
}

impl Sky<'_> {
    fn observe(&self, t: f64) -> Sample {
        let (az, alt, radius) = sun_position(t, self.lat, self.lon);
        let limb = alt + radius;
        let fine = self.fine.and_then(|g| g.at(az));
        let visible = if (ALT_LOW..=ALT_HIGH).contains(&limb) {
            fine.or_else(|| self.coarse.at(az))
                .flatten()
                .map(|h| limb > h)
        } else {
            None
        };
        Sample {
            t,
            az,
            limb,
            visible,
            fine: fine.is_some(),
        }
    }

    /// Whether the terrain hides the sun all of `[start, end]`: read and below
    /// the skyline throughout the band, and never above it, where it can't be.
    fn hidden(&self, start: f64, end: f64) -> bool {
        let mut read = false;
        for t in minutes(start, end) {
            let s = self.observe(t);
            if s.limb > ALT_HIGH {
                return false;
            }
            if s.limb >= ALT_LOW {
                match s.visible {
                    Some(false) => read = true,
                    _ => return false,
                }
            }
        }
        read
    }

    /// Where the limb crosses the skyline over `[start, end]`, bisected when
    /// asked; only between readable neighbours.
    fn crossings(&self, start: f64, end: f64, bisect: bool) -> Vec<Crossing> {
        let mut out = Vec::new();
        let mut last: Option<Sample> = None;
        for t in minutes(start, end) {
            let s = self.observe(t);
            let Some(v) = s.visible else {
                last = None;
                continue;
            };
            if let Some(l) = last
                && l.visible != s.visible
            {
                let (mut lo, mut hi) = (l, s);
                if bisect {
                    for _ in 0..BISECT_STEPS {
                        let mid = self.observe((lo.t + hi.t) / 2.0);
                        if mid.visible.is_none() {
                            break;
                        }
                        if mid.visible == lo.visible {
                            lo = mid;
                        } else {
                            hi = mid;
                        }
                    }
                }
                out.push(Crossing {
                    t: hi.t,
                    rise: v,
                    az: (l.az, s.az),
                    seam: l.fine != s.fine,
                });
            }
            last = Some(s);
        }
        out
    }
}

/// Fine bearings not cast yet around the crossings `pick` keeps, earliest days
/// first, while the budget lasts.
fn fine_wanted(
    sky: &Sky,
    days: &[(f64, f64)],
    fine: &Grid,
    pick: impl Fn(&Crossing) -> bool,
) -> BTreeSet<i64> {
    let mut want = BTreeSet::new();
    for &(start, end) in days {
        for c in sky.crossings(start, end, false).iter().filter(|c| pick(c)) {
            let d = (c.az.1 - c.az.0 + 540.0).rem_euclid(360.0) - 180.0;
            let mut these = BTreeSet::new();
            let mut b = c.az.0 + d.min(0.0) - MARGIN;
            while b <= c.az.0 + d.max(0.0) + MARGIN {
                these.extend(fine.around(b));
                b += FINE;
            }
            these.retain(|k| !fine.rays.contains_key(k));
            if fine.rays.len() + want.union(&these).count() > MAX_FINE {
                return want;
            }
            want.append(&mut these);
        }
    }
    want
}

/// Each day's first rise and last set over the terrain. `bounds` are the
/// days' edges, epoch ms, so `n + 1` of them for `n` days.
#[allow(clippy::too_many_arguments, clippy::cast_precision_loss)]
pub fn sun_days(
    root: &Path,
    doc: &Doc,
    lon: f64,
    lat: f64,
    eye_height: f64,
    eye_search_radius: f64,
    range: f64,
    bounds: &[i64],
) -> Result<Answer> {
    let eye = panorama::eye_elevation(root, doc, lon, lat, eye_height, eye_search_radius)?;
    let at = (lon, lat);
    let days: Vec<(f64, f64)> = bounds
        .windows(2)
        .map(|w| (w[0] as f64, w[1] as f64))
        .collect();

    // Every bearing the sun takes within the band, at the coarse step.
    let mut coarse = Grid::new(COARSE);
    let mut want = BTreeSet::new();
    for &(start, end) in &days {
        for t in minutes(start, end) {
            let (az, alt, radius) = sun_position(t, lat, lon);
            if (ALT_LOW..=ALT_HIGH).contains(&(alt + radius)) {
                want.extend(coarse.around(az));
            }
        }
    }
    coarse.cast(root, doc, at, eye, range, &want)?;

    let mut fine = Grid::new(FINE);
    let rough = Sky {
        lat,
        lon,
        coarse: &coarse,
        fine: None,
    };
    // TODO past the budget, a day's path can cross an earlier day's fine strip,
    // and the skyline's jump at its edge then counts as a crossing.
    let want = fine_wanted(&rough, &days, &fine, |_| true);
    fine.cast(root, doc, at, eye, range, &want)?;

    // A crossing at the fine rays' edge lies past it, or is only the skyline's
    // jump there: reach further and look again.
    for _ in 0..SEAM_ROUNDS {
        let sky = Sky {
            lat,
            lon,
            coarse: &coarse,
            fine: Some(&fine),
        };
        let want = fine_wanted(&sky, &days, &fine, |c| c.seam);
        if want.is_empty() {
            break;
        }
        fine.cast(root, doc, at, eye, range, &want)?;
    }

    let sky = Sky {
        lat,
        lon,
        coarse: &coarse,
        fine: Some(&fine),
    };
    #[allow(clippy::cast_possible_truncation)]
    let days = days
        .iter()
        .map(|&(start, end)| {
            let cs = sky.crossings(start, end, true);
            Day {
                hidden: cs.is_empty() && sky.hidden(start, end),
                rise: cs.iter().find(|c| c.rise).map(|c| c.t.round() as i64),
                set: cs
                    .iter()
                    .rev()
                    .find(|c| !c.rise)
                    .map(|c| c.t.round() as i64),
            }
        })
        .collect();

    // Runs of degrees any ray looked along, for crediting what it saw.
    #[allow(clippy::cast_possible_truncation)]
    let looked: BTreeSet<i64> = coarse
        .rays
        .keys()
        .copied()
        .chain(
            fine.rays
                .keys()
                .map(|&k| (k as f64 * FINE / COARSE).floor() as i64),
        )
        .collect();
    let mut arcs: Vec<(f64, f64)> = Vec::new();
    let mut prev: Option<i64> = None;
    for &k in &looked {
        let b = k as f64 * COARSE;
        match (prev, arcs.last_mut()) {
            (Some(p), Some(arc)) if k == p + 1 => arc.1 += COARSE,
            _ => arcs.push((b, COARSE)),
        }
        prev = Some(k);
    }

    Ok(Answer { eye, days, arcs })
}

/// The sun over one point of a route at the time it is passed, degrees.
pub struct Passed {
    pub azimuth: f64,
    /// The disc's centre, apparent.
    pub altitude: f64,
    /// The skyline under the sun. `None` without elevation data, and where the
    /// sun is too low for any skyline to show it.
    pub horizon: Option<f64>,
}

/// The sun along a route of `(lon, lat, epoch ms)`: one ray per point, towards
/// where the sun stands then.
pub fn along_route(
    root: &Path,
    doc: &Doc,
    points: &[(f64, f64, f64)],
    eye_height: f64,
    eye_search_radius: f64,
    range: f64,
    cancel: &Cancel,
) -> Result<Vec<Passed>> {
    let levels = (doc.grid.coarsest_level, doc.grid.finest_level);

    // Neighbours share the blocks their rays cross, so each thread keeps to
    // one stretch of the route.
    let chunk = points.len().div_ceil(rayon::current_num_threads()).max(1);

    let parts = points
        .par_chunks(chunk)
        .map(|stretch| -> Result<Vec<Passed>> {
            let mut pyr = Pyramid::open(root, doc)?;
            stretch
                .iter()
                .map(|&(lon, lat, time)| {
                    cancel.check()?;
                    let (azimuth, altitude, radius) = sun_position(time, lat, lon);
                    let horizon = if altitude + radius < ALT_LOW {
                        None
                    } else {
                        // Its only error is a point without elevation data.
                        panorama::ground_elevation(&mut pyr, lon, lat, eye_search_radius)
                            .ok()
                            .and_then(|ground| {
                                let eye = ground + eye_height;
                                panorama::horizon_ray(
                                    &mut pyr,
                                    levels,
                                    (lon, lat),
                                    eye,
                                    range,
                                    azimuth,
                                )
                            })
                    };
                    Ok(Passed {
                        azimuth,
                        altitude,
                        horizon,
                    })
                })
                .collect()
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(parts.into_iter().flatten().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sun_rises_over_bratislava_at_the_almanac_time() {
        // 2026-06-21 02:51 UTC, 04:51 CEST.
        let rise = 1_782_010_260_000.0;
        let (az, alt, radius) = sun_position(rise, 48.1486, 17.1077);
        assert!((alt + radius).abs() < 0.3, "limb at {}", alt + radius);
        assert!((az - 51.0).abs() < 2.0, "azimuth {az}");
    }

    #[test]
    fn fine_rays_move_the_crossing() {
        let mut coarse = Grid::new(COARSE);
        for k in 0..coarse.n {
            coarse.rays.insert(k, Some(0.0));
        }
        // A 2-degree ridge where the sun rises, seen only by fine rays.
        let mut fine = Grid::new(FINE);
        for k in 0..fine.n {
            fine.rays.insert(k, Some(2.0));
        }
        let day = (1_782_000_000_000.0, 1_782_000_000_000.0 + 86_400_000.0);
        let at = |fine| {
            let sky = Sky {
                lat: 48.1486,
                lon: 17.1077,
                coarse: &coarse,
                fine,
            };
            sky.crossings(day.0, day.1, true)
                .into_iter()
                .find(|c| c.rise)
                .map(|c| c.t)
                .unwrap()
        };
        let level = at(None);
        assert!((level - 1_782_010_260_000.0).abs() < 120_000.0);
        // The sun climbs ~2 degrees in a quarter of an hour at that latitude.
        assert!(at(Some(&fine)) - level > 10.0 * 60_000.0);
    }

    #[test]
    fn a_high_skyline_hides_the_winter_sun() {
        let mut coarse = Grid::new(COARSE);
        for k in 0..coarse.n {
            coarse.rays.insert(k, Some(20.0));
        }
        let sky = Sky {
            lat: 48.1486,
            lon: 17.1077,
            coarse: &coarse,
            fine: None,
        };
        // 2026-12-27 UTC: the sun peaks at about 18.5 degrees.
        let start = 1_798_329_600_000.0;
        let end = start + 86_400_000.0;
        assert!(sky.crossings(start, end, false).is_empty());
        assert!(sky.hidden(start, end));
        // In June it climbs past the band, where nothing is said.
        let june = 1_782_000_000_000.0;
        assert!(!sky.hidden(june, june + 86_400_000.0));
    }

    #[test]
    fn a_crossing_at_the_fine_rays_edge_reaches_past_it() {
        let mut coarse = Grid::new(COARSE);
        for k in 0..coarse.n {
            coarse.rays.insert(k, Some(0.0));
        }
        // Fine rays well after sunrise, reading a skyline far above the sun.
        let mut fine = Grid::new(FINE);
        for k in 1400..1440 {
            fine.rays.insert(k, Some(30.0));
        }
        let sky = Sky {
            lat: 48.1486,
            lon: 17.1077,
            coarse: &coarse,
            fine: Some(&fine),
        };
        let day = (1_782_000_000_000.0, 1_782_000_000_000.0 + 86_400_000.0);
        let seams: Vec<bool> = sky
            .crossings(day.0, day.1, false)
            .iter()
            .map(|c| c.seam)
            .collect();
        assert_eq!(seams, [false, true, true, false]);

        let want = fine_wanted(&sky, &[day], &fine, |c| c.seam);
        assert!(want.contains(&1399) && want.contains(&1440));
        assert!(want.iter().all(|k| !fine.rays.contains_key(k)));
    }

    #[test]
    fn grid_reads_across_north() {
        let mut g = Grid::new(1.0);
        g.rays.insert(359, Some(0.0));
        g.rays.insert(0, Some(2.0));
        assert_eq!(g.at(359.5), Some(Some(1.0)));
        assert_eq!(g.at(10.0), None);
    }
}
