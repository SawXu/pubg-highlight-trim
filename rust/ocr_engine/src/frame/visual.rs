use super::BgrFrame;
use crate::scanner::Health;

// Sample HUD coordinates in a 2560 x 1440 reference frame.
fn pixel(f: &BgrFrame, x: usize, y: usize) -> [u8; 3] {
    let w = f.width as usize;
    let i = ((y * f.height as usize / 1440) * w + x * w / 2560) * 3;
    [f.pixels[i], f.pixels[i + 1], f.pixels[i + 2]]
}

fn light(f: &BgrFrame, x: usize, y: usize) -> i32 {
    let [b, g, r] = pixel(f, x, y);
    (b as i32 + 2 * g as i32 + r as i32) / 4
}

pub fn panel_risk(f: &BgrFrame) -> bool {
    [38, 51, 66]
        .into_iter()
        .filter(|&y| {
            [(1140, 1080), (1420, 1480)].into_iter().all(|(x, side)| {
                let inside = light(f, x, y);
                (95..=165).contains(&inside)
                    && inside - light(f, side, y) >= 25
                    && inside - light(f, x, 18) >= 15
                    && inside - light(f, x, 88) >= 15
            })
        })
        .count()
        >= 2
        || timestamp_column(f)
}

// The log has one- or two-digit minutes, a colon and two seconds digits.
fn timestamp_column(f: &BgrFrame) -> bool {
    (579..=591).any(|x| {
        let mut rows = 0;
        // Rows are spaced 22/540 of the frame height apart.
        for row in 0..18 {
            let center = 218 + row * 176 / 3;
            if !(center - 3..=center + 3).any(|y| {
                let background = light(f, x, y);
                if [x - 30, x + 32]
                    .into_iter()
                    .any(|i| (light(f, i, y) - background).abs() > 14)
                {
                    return false;
                }
                let ink = |dx: usize, dy: usize| light(f, dx, dy) > background + 26;
                if !(2..=6).any(|d| ink(x, y - d)) || !(2..=6).any(|d| ink(x, y + d)) {
                    return false;
                }
                [x - 13, x + 4, x + 15].into_iter().all(|start| {
                    [y - 8, y + 3]
                        .into_iter()
                        .all(|top| (start..start + 10).any(|i| (top..top + 6).any(|j| ink(i, j))))
                })
            }) {
                continue;
            }
            rows += 1;
            if rows == 3 {
                return true;
            }
        }
        false
    })
}

pub fn health(f: &BgrFrame) -> Health {
    if f.height < 360 || f.width < 640 {
        return Health::Unknown;
    }
    // The boost strip sits immediately above the main fill (1373..1400).
    // Require horizontal boundaries so scene colors alone cannot imply health.
    let mut edges = 0;
    let mut orange = 0;
    let mut white = 0;
    for x in (1010..1548).step_by(6) {
        let edge = |inside, outside| {
            pixel(f, x, inside)
                .into_iter()
                .zip(pixel(f, x, outside))
                .any(|(a, b)| a.abs_diff(b) > 20)
        };
        if edge(1375, 1372) && edge(1397, 1401) {
            edges += 1;
        }
        if x < 1090 {
            for y in [1378, 1386, 1394] {
                let [b, g, r] = pixel(f, x, y);
                if r.abs_diff(162) <= 30 && g.abs_diff(92) <= 25 && b <= 60 {
                    orange += 1;
                }
                if r.min(g).min(b) >= 120 && r.max(g).max(b) - r.min(g).min(b) <= 25 {
                    white += 1;
                }
            }
        }
    }
    if edges < 10 {
        Health::Missing
    } else if orange >= 25 {
        Health::Downed
    } else if white >= 30 {
        Health::Normal
    } else {
        Health::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn paint(
        f: &mut BgrFrame,
        xs: std::ops::Range<usize>,
        ys: std::ops::Range<usize>,
        color: [u8; 3],
    ) {
        for y in ys {
            for x in xs.clone() {
                let i = (y * 1280 + x) * 3;
                f.pixels[i..i + 3].copy_from_slice(&color);
            }
        }
    }
    #[test]
    fn active_center_tab_alone_is_risky() {
        let mut f = BgrFrame::new(1280, 720, vec![65; 1280 * 720 * 3]).unwrap();
        assert!(!panel_risk(&f));
        paint(&mut f, 555..724, 0..60, [120; 3]);
        assert!(!panel_risk(&f));
        paint(&mut f, 555..724, 0..60, [65; 3]);
        paint(&mut f, 555..724, 14..39, [120; 3]);
        assert!(panel_risk(&f));
    }
    #[test]
    fn three_aligned_timestamps_are_risky_without_tab() {
        let mut f = BgrFrame::new(1280, 720, vec![65; 1280 * 720 * 3]).unwrap();
        for (n, y) in [109, 138, 168].into_iter().enumerate() {
            for x in [285, 295, 301] {
                paint(&mut f, x..x + 2, y - 4..y + 5, [150; 3]);
            }
            for top in [y - 2, y + 2] {
                paint(&mut f, 290..292, top..top + 1, [150; 3]);
            }
            assert_eq!(panel_risk(&f), n == 2);
        }
    }

    #[test]
    fn health_uses_main_fill_and_ignores_boost() {
        let mut f = BgrFrame::new(1280, 720, vec![65; 1280 * 720 * 3]).unwrap();
        paint(&mut f, 503..550, 682..685, [9, 92, 162]);
        assert_eq!(health(&f), Health::Missing);
        paint(&mut f, 503..750, 687..700, [170; 3]);
        assert_eq!(health(&f), Health::Normal);
        paint(&mut f, 503..550, 687..700, [9, 92, 162]);
        assert_eq!(health(&f), Health::Downed);
        paint(&mut f, 503..750, 687..700, [225, 100, 10]);
        assert_eq!(health(&f), Health::Unknown);
    }
}
