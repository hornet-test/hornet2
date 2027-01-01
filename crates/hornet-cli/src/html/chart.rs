//! Line and column charts over time, as SVG. Without scripts, the values of an interval
//! show as the tooltip that browsers make of `<title>`.

use std::fmt::Write;

use crate::junit::escape;

const WIDTH: f64 = 520.0;
const HEIGHT: f64 = 190.0;
const LEFT: f64 = 48.0;
const RIGHT: f64 = 12.0;
const TOP: f64 = 10.0;
const BOTTOM: f64 = 24.0;

pub struct Series {
    pub name: &'static str,
    /// One value for each interval; `None` leaves a gap.
    pub values: Vec<Option<f64>>,
}

/// A chart of up to three series on one scale. `times` are the intervals in
/// seconds, `unit` is for the heading and the tooltips.
pub fn lines(title: &str, unit: &str, times: &[(f64, f64)], series: &[Series]) -> String {
    chart(title, unit, times, series, false)
}

/// Like [`lines`], for up to five series that add up: a column of parts for
/// each interval.
pub fn columns(title: &str, unit: &str, times: &[(f64, f64)], series: &[Series]) -> String {
    chart(title, unit, times, series, true)
}

fn chart(
    title: &str,
    unit: &str,
    times: &[(f64, f64)],
    series: &[Series],
    stacked: bool,
) -> String {
    let end = times.last().map_or(1.0, |(_, to)| *to).max(1e-9);
    let max = if stacked {
        let sum = |j| series.iter().filter_map(|s: &Series| s.values[j]).sum();
        (0..times.len()).map(sum).fold(0.0, f64::max)
    } else {
        let values = series.iter().flat_map(|s| s.values.iter().flatten());
        values.copied().fold(0.0, f64::max)
    };
    let step = tick(max, 4.0);
    // The first tick at or above every value.
    let highest = (max / step - 1e-9).ceil().max(1.0) * step;
    let x = |t: f64| LEFT + t / end * (WIDTH - LEFT - RIGHT);
    let y = |v: f64| HEIGHT - BOTTOM - v / highest * (HEIGHT - TOP - BOTTOM);

    let mut out = format!(
        "<figure class=\"card\"><figcaption><b>{}</b>",
        escape(title)
    );
    let _ = write!(out, " <span class=\"muted\">{}</span>", escape(unit));
    if series.len() > 1 {
        for (i, s) in series.iter().enumerate() {
            let name = escape(s.name);
            let _ = write!(
                out,
                "<span class=\"key\"><i class=\"s{}\"></i>{name}</span>",
                i + 1
            );
        }
    }
    let _ = write!(
        out,
        "</figcaption>\n<div class=\"plot\"><svg viewBox=\"0 0 {WIDTH} {HEIGHT}\" role=\"img\" aria-label=\"{}\">\n",
        escape(title)
    );
    for n in 0..=(highest / step).round() as u32 {
        let value = f64::from(n) * step;
        let at = y(value);
        let class = if n == 0 { "axis" } else { "grid" };
        let _ = writeln!(
            out,
            "<line class=\"{class}\" x1=\"{LEFT}\" x2=\"{}\" y1=\"{at:.1}\" y2=\"{at:.1}\"/>\
             <text x=\"{}\" y=\"{:.1}\" text-anchor=\"end\">{}</text>",
            WIDTH - RIGHT,
            LEFT - 6.0,
            at + 4.0,
            number(value),
        );
    }
    let step = tick(end, 5.0);
    let mut t = 0.0;
    while t <= end * 1.0001 {
        // The last label would stick out if it were centered.
        let anchor = if x(t) > WIDTH - 30.0 { "end" } else { "middle" };
        let _ = writeln!(
            out,
            "<text x=\"{:.1}\" y=\"{}\" text-anchor=\"{anchor}\">{} s</text>",
            x(t),
            HEIGHT - 6.0,
            number(t),
        );
        t += step;
    }
    let mut tops = vec![0.0; times.len()];
    for (i, s) in series.iter().enumerate().filter(|_| stacked) {
        for (j, (from, to)) in times.iter().enumerate() {
            let value = s.values[j].unwrap_or_default();
            let (bottom, top) = (y(tops[j]), y(tops[j] + value));
            tops[j] += value;
            // A gap tells parts and columns apart, unless they are too thin.
            let tall = bottom - top;
            let gap = if tall > 3.0 && i > 0 { 1.0 } else { 0.0 };
            let wide = x(*to) - x(*from);
            let side = (wide * 0.15).min(3.0);
            if tall > 0.05 {
                let _ = writeln!(
                    out,
                    "<rect class=\"s{}\" x=\"{:.1}\" y=\"{top:.1}\" width=\"{:.1}\" height=\"{:.1}\"/>",
                    i + 1,
                    x(*from) + side,
                    wide - 2.0 * side,
                    tall - gap,
                );
            }
        }
    }
    for (i, s) in series.iter().enumerate().filter(|_| !stacked) {
        let at = |j: usize| x((times[j].0 + times[j].1) / 2.0);
        let (mut path, mut alone) = (String::new(), String::new());
        for (j, v) in s.values.iter().enumerate() {
            let Some(v) = v else { continue };
            let before = j > 0 && s.values[j - 1].is_some();
            let after = s.values.get(j + 1).is_some_and(Option::is_some);
            let command = if before { 'L' } else { 'M' };
            let _ = write!(path, "{command}{:.1} {:.1}", at(j), y(*v));
            if !before && !after {
                let _ = write!(
                    alone,
                    "<circle class=\"s{}\" cx=\"{:.1}\" cy=\"{:.1}\" r=\"4\"/>",
                    i + 1,
                    at(j),
                    y(*v)
                );
            }
        }
        let _ = writeln!(out, "<path class=\"s{}\" d=\"{path}\"/>{alone}", i + 1);
    }
    for (j, (from, to)) in times.iter().enumerate() {
        let mut tip = format!("{from:.1}–{to:.1} s");
        for s in series {
            let value = s.values[j].map_or("–".into(), number);
            let _ = write!(tip, "\n{}: {value} {unit}", s.name);
        }
        if stacked {
            let _ = write!(tip, "\nSum: {} {unit}", number(tops[j]));
        }
        let _ = writeln!(
            out,
            "<rect class=\"hit\" x=\"{:.1}\" y=\"{TOP}\" width=\"{:.1}\" height=\"{}\"><title>{}</title></rect>",
            x(*from),
            x(*to) - x(*from),
            HEIGHT - TOP - BOTTOM,
            escape(&tip),
        );
    }
    out.push_str("</svg></div></figure>\n");
    out
}

/// A round distance that divides `max` into about `parts` parts.
fn tick(max: f64, parts: f64) -> f64 {
    if max <= 0.0 {
        return 1.0;
    }
    let power = 10f64.powf((max / parts).log10().floor());
    let steps = [1.0, 2.0, 5.0, 10.0].map(|s| s * power);
    let fits = steps.into_iter().find(|s| max / s <= parts + 1e-9);
    fits.unwrap_or(10.0 * power)
}

/// As many digits as tell something.
pub fn number(v: f64) -> String {
    let digits = match v.abs() {
        a if a >= 100.0 || a.fract() < 1e-9 => 0,
        a if a >= 10.0 => 1,
        a if a >= 1.0 => 2,
        _ => 3,
    };
    let text = format!("{v:.digits$}");
    let (whole, rest) = text.split_once('.').unwrap_or((&text, ""));
    let mut out = String::new();
    for (i, c) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    match rest.trim_end_matches('0') {
        "" => out,
        rest => format!("{out}.{rest}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_round_ticks() {
        for (max, step) in [
            (0.0, 1.0),
            (4.0, 1.0),
            (97.0, 50.0),
            (0.3, 0.1),
            (7200.0, 2000.0),
        ] {
            assert!(
                (tick(max, 4.0) - step).abs() < 1e-9,
                "{max}: {}",
                tick(max, 4.0)
            );
        }
    }

    #[test]
    fn writes_short_numbers() {
        let all = [0.0, 0.1234, 3.5, 12.34, 1234.5, 1_234_567.0].map(number);
        assert_eq!(all, ["0", "0.123", "3.5", "12.3", "1,234", "1,234,567"]);
    }

    #[test]
    fn stacks_parts_on_each_other() {
        let part = |name, v| Series {
            name,
            values: vec![Some(v), None],
        };
        let parts = [part("a", 3.0), part("b", 1.0)];
        let svg = columns("t", "ms", &[(0.0, 1.0), (1.0, 2.0)], &parts);
        // From the top of the chart to its axis, one quarter for `b`.
        assert!(
            svg.contains("y=\"49.0\"") && svg.contains("height=\"117.0\""),
            "{svg}"
        );
        assert!(
            svg.contains("y=\"10.0\"") && svg.contains("height=\"38.0\""),
            "{svg}"
        );
        assert_eq!(svg.matches("<rect class=\"s").count(), 2, "{svg}");
        assert!(svg.contains("b: 1 ms\nSum: 4 ms"), "{svg}");
    }

    #[test]
    fn leaves_gaps_where_there_is_no_value() {
        let values = vec![Some(1.0), Some(2.0), None, Some(3.0)];
        let times = [(0.0, 1.0), (1.0, 2.0), (2.0, 3.0), (3.0, 4.0)];
        let svg = lines(
            "t",
            "ms",
            &times,
            &[Series {
                name: "p50",
                values,
            }],
        );
        assert_eq!(svg.matches('M').count(), 2, "{svg}");
        assert_eq!(svg.matches("<circle").count(), 1, "{svg}");
        assert!(svg.contains("2.0–3.0 s\np50: – ms"), "{svg}");
    }
}
