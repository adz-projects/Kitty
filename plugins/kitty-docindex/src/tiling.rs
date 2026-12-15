//! Topic segmentation by TextTiling (Hearst 1994, 1997), at paragraph
//! boundaries.
//!
//! At every boundary between two units (blocks), the words in a window before
//! it are compared with the words in a window after it. Where one topic holds,
//! the two windows share vocabulary and the similarity stays high; where the
//! topic changes it falls into a valley. Each valley is scored by its depth,
//! how far it falls below the nearest peaks on either side, and the deepest
//! valleys become boundaries, subject to the size limits the caller sets.
//! Deterministic: the same text always gives the same boundaries.

use std::collections::HashMap;

/// One unit of text: its content-word stems and its size in tokens.
pub struct Unit {
    pub stems: Vec<String>,
    pub tokens: usize,
}

/// How eagerly to cut.
#[derive(Clone, Copy)]
pub struct Params {
    /// Content words on each side of a boundary.
    pub window: usize,
    /// No segment smaller than this many tokens…
    pub min: usize,
    /// …and none larger, where a boundary can be found.
    pub max: usize,
    /// Boundaries need a valley this many standard deviations below
    /// (negative) or above (positive) the mean depth. Hearst's cut-off is -0.5.
    pub cutoff_sd: f64,
}

fn counts<'a>(units: impl Iterator<Item = &'a Unit>, window: usize) -> HashMap<&'a str, f64> {
    let mut m: HashMap<&str, f64> = HashMap::new();
    let mut n = 0;
    for u in units {
        for s in &u.stems {
            *m.entry(s.as_str()).or_default() += 1.0;
            n += 1;
        }
        if n >= window {
            break;
        }
    }
    m
}

fn cosine(a: &HashMap<&str, f64>, b: &HashMap<&str, f64>) -> f64 {
    let dot: f64 = a.iter().filter_map(|(k, v)| b.get(k).map(|w| v * w)).sum();
    let na: f64 = a.values().map(|v| v * v).sum::<f64>().sqrt();
    let nb: f64 = b.values().map(|v| v * v).sum::<f64>().sqrt();
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na * nb)
    }
}

/// The similarity across each boundary: `scores[i]` is between unit `i` and
/// unit `i + 1`, smoothed with its neighbours.
pub fn similarities(units: &[Unit], window: usize) -> Vec<f64> {
    if units.len() < 2 {
        return Vec::new();
    }
    let raw: Vec<f64> = (0..units.len() - 1)
        .map(|i| {
            let left = counts(units[..=i].iter().rev(), window);
            let right = counts(units[i + 1..].iter(), window);
            cosine(&left, &right)
        })
        .collect();
    (0..raw.len())
        .map(|i| {
            let lo = i.saturating_sub(1);
            let hi = (i + 1).min(raw.len() - 1);
            raw[lo..=hi].iter().sum::<f64>() / (hi - lo + 1) as f64
        })
        .collect()
}

/// Depth of each valley: the rise to the nearest peak on the left plus the
/// rise to the nearest peak on the right.
pub fn depths(scores: &[f64]) -> Vec<f64> {
    (0..scores.len())
        .map(|i| {
            let s = scores[i];
            let mut lp = s;
            let mut j = i;
            while j > 0 && scores[j - 1] >= lp {
                lp = scores[j - 1];
                j -= 1;
            }
            let mut rp = s;
            let mut j = i;
            while j + 1 < scores.len() && scores[j + 1] >= rp {
                rp = scores[j + 1];
                j += 1;
            }
            (lp - s) + (rp - s)
        })
        .collect()
}

/// Segment `units`; returns the index of the first unit of every segment
/// after the first. Each boundary also carries its depth, for the caller.
pub fn segment(units: &[Unit], p: Params) -> Vec<(usize, f64)> {
    if units.len() < 2 {
        return Vec::new();
    }
    let total: usize = units.iter().map(|u| u.tokens).sum();
    if total <= p.max && p.cutoff_sd >= 0.0 {
        return Vec::new();
    }
    let depth = depths(&similarities(units, p.window));
    // prefix[i] = tokens in units[..i]
    let mut prefix = vec![0usize; units.len() + 1];
    for (i, u) in units.iter().enumerate() {
        prefix[i + 1] = prefix[i] + u.tokens;
    }
    // A boundary b means a segment starts at unit b (gap b-1).
    let size = |a: usize, b: usize| prefix[b] - prefix[a];

    let mean = depth.iter().sum::<f64>() / depth.len() as f64;
    let sd = (depth.iter().map(|d| (d - mean).powi(2)).sum::<f64>() / depth.len() as f64).sqrt();
    let cutoff = mean + p.cutoff_sd * sd;

    let mut order: Vec<usize> = (0..depth.len()).collect();
    order.sort_by(|a, b| depth[*b].total_cmp(&depth[*a]).then(a.cmp(b)));

    let mut chosen: Vec<usize> = Vec::new(); // boundary unit indices, sorted
    let fits = |chosen: &[usize], b: usize, min: usize| {
        let pos = chosen.partition_point(|&c| c < b);
        let lo = if pos == 0 { 0 } else { chosen[pos - 1] };
        let hi = chosen.get(pos).copied().unwrap_or(units.len());
        size(lo, b) >= min && size(b, hi) >= min
    };
    // 1. Valleys deeper than the cut-off, deepest first.
    if total > p.max || p.cutoff_sd < 0.0 {
        for &g in &order {
            if depth[g] <= 0.0 || depth[g] < cutoff {
                break;
            }
            let b = g + 1;
            if fits(&chosen, b, p.min) {
                let pos = chosen.partition_point(|&c| c < b);
                chosen.insert(pos, b);
            }
        }
    }
    // 2. Any segment still over the maximum is cut at its deepest valley that
    //    leaves both sides at least the minimum (or, failing that, the most
    //    even split).
    loop {
        let mut bounds = vec![0];
        bounds.extend(chosen.iter().copied());
        bounds.push(units.len());
        let over = bounds
            .windows(2)
            .find(|w| size(w[0], w[1]) > p.max && w[1] - w[0] >= 2)
            .map(|w| (w[0], w[1]));
        let Some((lo, hi)) = over else { break };
        let best = (lo + 1..hi)
            .filter(|&b| size(lo, b) >= p.min && size(b, hi) >= p.min)
            .max_by(|a, b| depth[a - 1].total_cmp(&depth[b - 1]).then(b.cmp(a)))
            .or_else(|| (lo + 1..hi).min_by_key(|&b| size(lo, b).abs_diff(size(b, hi))));
        match best {
            Some(b) => {
                let pos = chosen.partition_point(|&c| c < b);
                chosen.insert(pos, b);
            }
            None => break,
        }
    }
    chosen.into_iter().map(|b| (b, depth[b - 1])).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(words: &str) -> Unit {
        let stems: Vec<String> = words.split_whitespace().map(str::to_string).collect();
        Unit {
            tokens: stems.len() * 2,
            stems,
        }
    }

    #[test]
    fn finds_the_change_of_topic() {
        let mut units = Vec::new();
        for _ in 0..6 {
            units.push(unit("tariff steel import duty trade tariff steel export"));
        }
        for _ in 0..6 {
            units.push(unit(
                "vaccine trial patient dose immune vaccine trial cohort",
            ));
        }
        let cuts = segment(
            &units,
            Params {
                window: 24,
                min: 20,
                max: 80,
                cutoff_sd: -0.5,
            },
        );
        assert!(cuts.iter().any(|(b, _)| *b == 6), "{cuts:?}");
    }

    #[test]
    fn respects_the_maximum() {
        let units: Vec<Unit> = (0..40)
            .map(|_| unit("same words every time here"))
            .collect();
        let cuts = segment(
            &units,
            Params {
                window: 20,
                min: 20,
                max: 100,
                cutoff_sd: -0.5,
            },
        );
        let mut bounds = vec![0];
        bounds.extend(cuts.iter().map(|c| c.0));
        bounds.push(40);
        assert!(bounds.windows(2).all(|w| (w[1] - w[0]) * 10 <= 100));
    }
}
