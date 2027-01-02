use anyhow::{bail, Context, Result};

use crate::config::{VirtualMonitorRect, MAX_VIRTUAL_OUTPUTS};
use crate::ipc::SplitDirection;

/// Parse a monitor specification string in `[name=]WxH+X+Y` format.
pub fn parse_monitor_spec(spec: &str, idx: usize) -> Result<VirtualMonitorRect> {
    let (name, geom) = match spec.split_once('=') {
        Some((n, g)) => {
            let trimmed = n.trim();
            if trimmed.is_empty() {
                bail!("monitor name cannot be empty in '{spec}'");
            }
            (trimmed.to_string(), g.trim())
        }
        None => (format!("mon-{idx}"), spec.trim()),
    };

    let mut plus_parts = geom.split('+');
    let dims = plus_parts
        .next()
        .context("missing WxH dimensions in monitor spec")?;
    let x_str = plus_parts
        .next()
        .context("missing +X offset in monitor spec (expected WxH+X+Y)")?;
    let y_str = plus_parts
        .next()
        .context("missing +Y offset in monitor spec (expected WxH+X+Y)")?;
    if plus_parts.next().is_some() {
        bail!("invalid monitor spec '{spec}' (expected [name=]WxH+X+Y)");
    }

    let (w_str, h_str) = dims
        .split_once('x')
        .or_else(|| dims.split_once('X'))
        .context("missing 'x' in WxH dimensions")?;

    let width: u32 = w_str
        .parse()
        .with_context(|| format!("invalid width '{w_str}' in '{spec}'"))?;
    let height: u32 = h_str
        .parse()
        .with_context(|| format!("invalid height '{h_str}' in '{spec}'"))?;
    if width == 0 || height == 0 {
        bail!("monitor dimensions must be greater than 0 in '{spec}'");
    }
    let x: u32 = x_str
        .parse()
        .with_context(|| format!("invalid x offset '{x_str}' in '{spec}'"))?;
    let y: u32 = y_str
        .parse()
        .with_context(|| format!("invalid y offset '{y_str}' in '{spec}'"))?;

    Ok(VirtualMonitorRect {
        name,
        x,
        y,
        width,
        height,
        refresh_hz: 0,
    })
}

/// Split one monitor inside `monitors` (matched by name or numeric index) along `direction`,
/// enforcing `max_outputs`.
pub fn split_monitor_in_list(
    monitors: &[VirtualMonitorRect],
    target: &str,
    direction: SplitDirection,
    ratio: f32,
    max_outputs: usize,
) -> Result<(String, Vec<VirtualMonitorRect>)> {
    if !(0.1..=0.9).contains(&ratio) {
        bail!("split ratio must be between 0.1 and 0.9 (got {ratio})");
    }
    let effective_max = if max_outputs == 0 {
        MAX_VIRTUAL_OUTPUTS as usize
    } else {
        max_outputs.min(MAX_VIRTUAL_OUTPUTS as usize)
    };
    if monitors.len() >= effective_max {
        bail!(
            "cannot split: layout already has {} monitors (max_outputs = {effective_max})",
            monitors.len()
        );
    }

    let idx = monitors
        .iter()
        .enumerate()
        .position(|(i, m)| m.name == target || i.to_string() == target)
        .with_context(|| {
            format!("monitor '{target}' not found in active layout")
        })?;

    let mut out = monitors.to_vec();
    let orig = out.remove(idx);

    let mut used_names: std::collections::HashSet<String> =
        out.iter().map(|m| m.name.clone()).collect();
    let mut alloc_name = |base: String| -> String {
        if used_names.insert(base.clone()) {
            return base;
        }
        for n in 2u32.. {
            let cand = format!("{base}-{n}");
            if used_names.insert(cand.clone()) {
                return cand;
            }
        }
        unreachable!()
    };

    let (first, second) = match direction {
        SplitDirection::Horizontal => {
            let h1 = (((orig.height as f32 * ratio).round() as u32) & !1).max(64);
            let h2 = orig.height.saturating_sub(h1);
            if h2 < 64 {
                bail!("monitor '{}' is too short to split horizontally", orig.name);
            }
            let name1 = alloc_name(format!("{}-top", orig.name));
            let name2 = alloc_name(format!("{}-bottom", orig.name));
            (
                VirtualMonitorRect {
                    name: name1,
                    x: orig.x,
                    y: orig.y,
                    width: orig.width,
                    height: h1,
                    refresh_hz: orig.refresh_hz,
                },
                VirtualMonitorRect {
                    name: name2,
                    x: orig.x,
                    y: orig.y + h1,
                    width: orig.width,
                    height: h2,
                    refresh_hz: orig.refresh_hz,
                },
            )
        }
        SplitDirection::Vertical => {
            let w1 = (((orig.width as f32 * ratio).round() as u32) & !1).max(64);
            let w2 = orig.width.saturating_sub(w1);
            if w2 < 64 {
                bail!("monitor '{}' is too narrow to split vertically", orig.name);
            }
            let name1 = alloc_name(format!("{}-left", orig.name));
            let name2 = alloc_name(format!("{}-right", orig.name));
            (
                VirtualMonitorRect {
                    name: name1,
                    x: orig.x,
                    y: orig.y,
                    width: w1,
                    height: orig.height,
                    refresh_hz: orig.refresh_hz,
                },
                VirtualMonitorRect {
                    name: name2,
                    x: orig.x + w1,
                    y: orig.y,
                    width: w2,
                    height: orig.height,
                    refresh_hz: orig.refresh_hz,
                },
            )
        }
    };

    out.insert(idx, second);
    out.insert(idx, first);
    Ok((orig.name, out))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AspectLock {
    Height,
    Width,
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a.max(1)
}

/// Format a human-friendly aspect ratio label (e.g. "16:9", "21:9 (43:18)", "11:18 (0.61:1)").
pub fn format_aspect_ratio(width: u32, height: u32) -> String {
    if width == 0 || height == 0 {
        return "0:0".to_string();
    }
    let ratio = width as f64 / height as f64;
    let g = gcd(width, height);
    let rw = width / g;
    let rh = height / g;

    // Recognize common standard aspect ratios within 2.8% tolerance (covers 3440x1440 vs 21:9).
    const COMMON: &[(f64, &str)] = &[
        (16.0 / 9.0, "16:9"),
        (16.0 / 10.0, "16:10"),
        (21.0 / 9.0, "21:9"),
        (32.0 / 9.0, "32:9"),
        (4.0 / 3.0, "4:3"),
        (3.0 / 2.0, "3:2"),
        (1.0, "1:1"),
        (9.0 / 16.0, "9:16"),
    ];
    for &(std_r, label) in COMMON {
        if ((ratio - std_r) / std_r).abs() < 0.028 {
            if format!("{rw}:{rh}") == label {
                return label.to_string();
            }
            return format!("~{label} ({rw}:{rh})");
        }
    }

    if rw <= 32 && rh <= 32 {
        format!("{rw}:{rh} ({ratio:.2}:1)")
    } else {
        format!("{ratio:.2}:1")
    }
}

/// Resize `mon` to the target `aspect_w:aspect_h` ratio while keeping either `height`
/// or `width` locked, clamped inside `(phys_w, phys_h)`.
pub fn resize_to_aspect(
    mon: &mut VirtualMonitorRect,
    aspect_w: u32,
    aspect_h: u32,
    lock: AspectLock,
    phys_w: u32,
    phys_h: u32,
) {
    if aspect_w == 0 || aspect_h == 0 {
        return;
    }
    match lock {
        AspectLock::Height => {
            let raw_w = ((mon.height as f64) * (aspect_w as f64) / (aspect_h as f64)).round() as u32;
            let mut new_w = if phys_w > 0 {
                (raw_w & !1).clamp(64, phys_w.max(64))
            } else {
                (raw_w & !1).max(64)
            };
            if phys_w > 0 && new_w > phys_w {
                new_w = phys_w;
            }
            mon.width = new_w;
            if phys_w > 0 && mon.x.saturating_add(mon.width) > phys_w {
                mon.x = phys_w.saturating_sub(mon.width);
            }
        }
        AspectLock::Width => {
            let raw_h = ((mon.width as f64) * (aspect_h as f64) / (aspect_w as f64)).round() as u32;
            let mut new_h = if phys_h > 0 {
                (raw_h & !1).clamp(64, phys_h.max(64))
            } else {
                (raw_h & !1).max(64)
            };
            if phys_h > 0 && new_h > phys_h {
                new_h = phys_h;
            }
            mon.height = new_h;
            if phys_h > 0 && mon.y.saturating_add(mon.height) > phys_h {
                mon.y = phys_h.saturating_sub(mon.height);
            }
        }
    }
}

/// Clamp a virtual monitor rectangle so it never exceeds the physical screen bounds `(phys_w, phys_h)`.
/// Returns `true` if any coordinate or dimension was clamped.
pub fn clamp_to_physical(mon: &mut VirtualMonitorRect, phys_w: u32, phys_h: u32) -> bool {
    if phys_w < 64 || phys_h < 64 {
        return false;
    }
    let orig = mon.clone();
    let max_x = phys_w.saturating_sub(64);
    let max_y = phys_h.saturating_sub(64);
    mon.x = mon.x.min(max_x);
    mon.y = mon.y.min(max_y);
    let avail_w = phys_w.saturating_sub(mon.x).max(64);
    let avail_h = phys_h.saturating_sub(mon.y).max(64);
    mon.width = mon.width.clamp(64, avail_w);
    mon.height = mon.height.clamp(64, avail_h);
    *mon != orig
}

/// When `monitors[active_idx]` is resized or moved so that it overlaps another monitor,
/// trim the exact number of eaten pixels from the overlapped neighbor(s) along the
/// penetration axis (horizontal or vertical), keeping every monitor >= 64px and within
/// `(phys_w, phys_h)`.
pub fn resolve_overlaps(
    monitors: &mut [VirtualMonitorRect],
    active_idx: usize,
    phys_w: u32,
    phys_h: u32,
) {
    if active_idx >= monitors.len() {
        return;
    }
    clamp_to_physical(&mut monitors[active_idx], phys_w, phys_h);

    let max_iters = monitors.len().saturating_mul(4).max(8);
    for _ in 0..max_iters {
        let mut changed = false;
        for j in 0..monitors.len() {
            if j == active_idx {
                continue;
            }
            let a = monitors[active_idx].clone();
            let b = &mut monitors[j];
            if !a.overlaps(b) {
                continue;
            }
            changed = true;

            let ox1 = a.x.max(b.x);
            let ox2 = a.right().min(b.right());
            let oy1 = a.y.max(b.y);
            let oy2 = a.bottom().min(b.bottom());
            let overlap_w = ox2.saturating_sub(ox1);
            let overlap_h = oy2.saturating_sub(oy1);

            if overlap_w <= overlap_h {
                // Horizontal penetration: trim neighbor's left or right edge by `overlap_w`.
                let a_center_x = a.x as i64 * 2 + a.width as i64;
                let b_center_x = b.x as i64 * 2 + b.width as i64;
                if b_center_x >= a_center_x {
                    // Active pane ate into neighbor's left side.
                    let new_x = a.right();
                    let new_w = b.right().saturating_sub(new_x);
                    if new_w >= 64 {
                        b.x = new_x;
                        b.width = new_w;
                    } else {
                        // Stop active pane from crushing neighbor below 64px.
                        b.x = b.right().saturating_sub(64);
                        b.width = 64;
                        let limit_right = b.x;
                        monitors[active_idx].width =
                            limit_right.saturating_sub(monitors[active_idx].x).max(64);
                    }
                } else {
                    // Active pane ate into neighbor's right side.
                    let new_w = a.x.saturating_sub(b.x);
                    if new_w >= 64 {
                        b.width = new_w;
                    } else {
                        b.width = 64;
                        let min_a_x = b.right();
                        let a_right = monitors[active_idx].right();
                        monitors[active_idx].x = min_a_x;
                        monitors[active_idx].width = a_right.saturating_sub(min_a_x).max(64);
                    }
                }
            } else {
                // Vertical penetration: trim neighbor's top or bottom edge by `overlap_h`.
                let a_center_y = a.y as i64 * 2 + a.height as i64;
                let b_center_y = b.y as i64 * 2 + b.height as i64;
                if b_center_y >= a_center_y {
                    // Active pane ate into neighbor's top side.
                    let new_y = a.bottom();
                    let new_h = b.bottom().saturating_sub(new_y);
                    if new_h >= 64 {
                        b.y = new_y;
                        b.height = new_h;
                    } else {
                        b.y = b.bottom().saturating_sub(64);
                        b.height = 64;
                        let limit_bottom = b.y;
                        monitors[active_idx].height =
                            limit_bottom.saturating_sub(monitors[active_idx].y).max(64);
                    }
                } else {
                    // Active pane ate into neighbor's bottom side.
                    let new_h = a.y.saturating_sub(b.y);
                    if new_h >= 64 {
                        b.height = new_h;
                    } else {
                        b.height = 64;
                        let min_a_y = b.bottom();
                        let a_bottom = monitors[active_idx].bottom();
                        monitors[active_idx].y = min_a_y;
                        monitors[active_idx].height = a_bottom.saturating_sub(min_a_y).max(64);
                    }
                }
            }
            clamp_to_physical(&mut monitors[active_idx], phys_w, phys_h);
            clamp_to_physical(&mut monitors[j], phys_w, phys_h);
        }
        if !changed {
            break;
        }
    }
}

/// Expand `monitors[active_idx]` left/right and top/bottom into available gaps within
/// `(phys_w, phys_h)` without moving or overlapping any other monitor.
///
/// Evaluates both horizontal-first and vertical-first expansion orders and chooses the
/// resulting rectangle with the larger area. Returns `true` if the monitor changed.
pub fn fill_gaps(
    monitors: &mut [VirtualMonitorRect],
    active_idx: usize,
    phys_w: u32,
    phys_h: u32,
) -> bool {
    if phys_w == 0 || phys_h == 0 || active_idx >= monitors.len() {
        return false;
    }

    let orig = monitors[active_idx].clone();
    let mut base = orig.clone();
    clamp_to_physical(&mut base, phys_w, phys_h);

    let others: Vec<&VirtualMonitorRect> = monitors
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != active_idx)
        .map(|(_, m)| m)
        .collect();

    let expand_h = |mut m: VirtualMonitorRect| -> VirtualMonitorRect {
        let mut left_limit = 0u32;
        let mut right_limit = phys_w;
        let m_right = m.right();
        let m_bottom = m.bottom();
        for o in &others {
            if o.y < m_bottom && o.bottom() > m.y {
                if o.right() <= m.x {
                    left_limit = left_limit.max(o.right());
                } else if o.x >= m_right {
                    right_limit = right_limit.min(o.x);
                } else {
                    left_limit = left_limit.max(m.x);
                    right_limit = right_limit.min(m_right);
                }
            }
        }
        let new_x = left_limit.min(m.x);
        let new_right = right_limit.max(m_right);
        m.x = new_x;
        m.width = new_right.saturating_sub(new_x).max(64);
        m
    };

    let expand_v = |mut m: VirtualMonitorRect| -> VirtualMonitorRect {
        let mut top_limit = 0u32;
        let mut bottom_limit = phys_h;
        let m_right = m.right();
        let m_bottom = m.bottom();
        for o in &others {
            if o.x < m_right && o.right() > m.x {
                if o.bottom() <= m.y {
                    top_limit = top_limit.max(o.bottom());
                } else if o.y >= m_bottom {
                    bottom_limit = bottom_limit.min(o.y);
                } else {
                    top_limit = top_limit.max(m.y);
                    bottom_limit = bottom_limit.min(m_bottom);
                }
            }
        }
        let new_y = top_limit.min(m.y);
        let new_bottom = bottom_limit.max(m_bottom);
        m.y = new_y;
        m.height = new_bottom.saturating_sub(new_y).max(64);
        m
    };

    let hv = expand_v(expand_h(base.clone()));
    let vh = expand_h(expand_v(base));

    let hv_area = hv.width as u64 * hv.height as u64;
    let vh_area = vh.width as u64 * vh.height as u64;
    let best = if vh_area > hv_area { vh } else { hv };

    monitors[active_idx] = best;
    monitors[active_idx] != orig
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_common_and_custom_aspect_ratios() {
        assert_eq!(format_aspect_ratio(2560, 1440), "16:9");
        assert_eq!(format_aspect_ratio(3440, 1440), "~21:9 (43:18)");
        assert_eq!(format_aspect_ratio(880, 1440), "11:18 (0.61:1)");
    }

    #[test]
    fn resizes_with_locked_height_and_width() {
        let mut m = VirtualMonitorRect {
            name: "right".into(),
            x: 880,
            y: 0,
            width: 1720,
            height: 1440,
            refresh_hz: 0,
        };
        resize_to_aspect(&mut m, 16, 9, AspectLock::Height, 3440, 1440);
        assert_eq!(m.width, 2560);
        assert_eq!(m.height, 1440);
        assert_eq!(m.x, 880);

        resize_to_aspect(&mut m, 16, 9, AspectLock::Width, 3440, 1440);
        assert_eq!(m.width, 2560);
        assert_eq!(m.height, 1440);
    }

    #[test]
    fn trims_overlapped_neighbor_horizontally_and_vertically() {
        let mut mons = vec![
            VirtualMonitorRect {
                name: "left".into(),
                x: 0,
                y: 0,
                width: 1000, // widened by 120px into right
                height: 1440,
                refresh_hz: 0,
            },
            VirtualMonitorRect {
                name: "right".into(),
                x: 880,
                y: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 0,
            },
        ];
        resolve_overlaps(&mut mons, 0, 3440, 1440);
        assert_eq!(mons[0].width, 1000);
        assert_eq!(mons[1].x, 1000);
        assert_eq!(mons[1].width, 2440);

        let mut stacked = vec![
            VirtualMonitorRect {
                name: "top".into(),
                x: 0,
                y: 0,
                width: 880,
                height: 900, // grew 180px down into bottom
                refresh_hz: 0,
            },
            VirtualMonitorRect {
                name: "bottom".into(),
                x: 0,
                y: 720,
                width: 880,
                height: 720,
                refresh_hz: 0,
            },
        ];
        resolve_overlaps(&mut stacked, 0, 3440, 1440);
        assert_eq!(stacked[0].height, 900);
        assert_eq!(stacked[1].y, 900);
        assert_eq!(stacked[1].height, 540);
    }

    #[test]
    fn parses_named_and_unnamed_specs() {
        let a = parse_monitor_spec("top=880x720+0+0", 0).unwrap();
        assert_eq!(a.name, "top");
        assert_eq!((a.width, a.height, a.x, a.y), (880, 720, 0, 0));

        let b = parse_monitor_spec("2560x1440+880+0", 1).unwrap();
        assert_eq!(b.name, "mon-1");
        assert_eq!((b.width, b.height, b.x, b.y), (2560, 1440, 880, 0));
    }

    #[test]
    fn rejects_invalid_spec() {
        assert!(parse_monitor_spec("880x720", 0).is_err());
        assert!(parse_monitor_spec("880+0+0", 0).is_err());
        assert!(parse_monitor_spec("=880x720+0+0", 0).is_err());
        assert!(parse_monitor_spec("0x0+0+0", 0).is_err());
    }

    #[test]
    fn resize_to_aspect_does_not_collapse_when_physical_is_zero() {
        let mut m = VirtualMonitorRect {
            name: "main".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 0,
        };
        resize_to_aspect(&mut m, 16, 9, AspectLock::Height, 0, 0);
        assert_eq!(m.width, 1920);
        assert_eq!(m.height, 1080);

        resize_to_aspect(&mut m, 16, 9, AspectLock::Width, 0, 0);
        assert_eq!(m.width, 1920);
        assert_eq!(m.height, 1080);
    }

    #[test]
    fn split_enforces_max_outputs() {
        let base = vec![
            VirtualMonitorRect {
                name: "a".into(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                refresh_hz: 0,
            },
            VirtualMonitorRect {
                name: "b".into(),
                x: 800,
                y: 0,
                width: 800,
                height: 600,
                refresh_hz: 0,
            },
        ];
        let err = split_monitor_in_list(&base, "a", SplitDirection::Vertical, 0.5, 2).unwrap_err();
        assert!(err.to_string().contains("max_outputs"), "got: {err}");

        // Even when caller passes 0 or a value above MAX_VIRTUAL_OUTPUTS, the Hermes-KMS cap applies.
        let eight: Vec<VirtualMonitorRect> = (0..MAX_VIRTUAL_OUTPUTS)
            .map(|i| VirtualMonitorRect {
                name: format!("m-{i}"),
                x: i * 200,
                y: 0,
                width: 200,
                height: 600,
                refresh_hz: 0,
            })
            .collect();
        let err_zero =
            split_monitor_in_list(&eight, "m-0", SplitDirection::Vertical, 0.5, 0).unwrap_err();
        assert!(err_zero.to_string().contains("max_outputs = 8"), "got: {err_zero}");
        let err_high =
            split_monitor_in_list(&eight, "m-0", SplitDirection::Vertical, 0.5, 99).unwrap_err();
        assert!(err_high.to_string().contains("max_outputs = 8"), "got: {err_high}");
    }

    #[test]
    fn splits_monitor_horizontally_and_vertically() {
        let base = vec![
            VirtualMonitorRect {
                name: "left".into(),
                x: 0,
                y: 0,
                width: 880,
                height: 1440,
                refresh_hz: 0,
            },
            VirtualMonitorRect {
                name: "right".into(),
                x: 880,
                y: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 0,
            },
        ];

        let (orig, res) =
            split_monitor_in_list(&base, "left", SplitDirection::Horizontal, 0.5, 4).unwrap();
        assert_eq!(orig, "left");
        assert_eq!(res.len(), 3);
        assert_eq!(res[0].height, 720);
        assert_eq!(res[1].y, 720);
        assert_eq!(res[1].height, 720);
        assert_eq!(res[2].name, "right");
    }

    #[test]
    fn fill_gaps_expands_without_moving_or_overlapping_neighbors() {
        // 1. Single monitor expands to full physical bounds
        let mut single = vec![VirtualMonitorRect {
            name: "main".into(),
            x: 200,
            y: 100,
            width: 1920,
            height: 1080,
            refresh_hz: 0,
        }];
        assert!(fill_gaps(&mut single, 0, 3440, 1440));
        assert_eq!(
            (single[0].x, single[0].y, single[0].width, single[0].height),
            (0, 0, 3440, 1440)
        );
        // Second call is a no-op
        assert!(!fill_gaps(&mut single, 0, 3440, 1440));

        // 2. Three-pane layout with gaps around top-left
        let mut three = vec![
            VirtualMonitorRect {
                name: "left-top".into(),
                x: 20,
                y: 50,
                width: 800,
                height: 600,
                refresh_hz: 0,
            },
            VirtualMonitorRect {
                name: "left-bottom".into(),
                x: 0,
                y: 720,
                width: 880,
                height: 720,
                refresh_hz: 0,
            },
            VirtualMonitorRect {
                name: "right".into(),
                x: 880,
                y: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 0,
            },
        ];
        assert!(fill_gaps(&mut three, 0, 3440, 1440));
        assert_eq!(
            (three[0].x, three[0].y, three[0].width, three[0].height),
            (0, 0, 880, 720)
        );
        // Neighbors untouched and non-overlapping
        assert_eq!(
            (three[1].x, three[1].y, three[1].width, three[1].height),
            (0, 720, 880, 720)
        );
        assert_eq!(
            (three[2].x, three[2].y, three[2].width, three[2].height),
            (880, 0, 2560, 1440)
        );
        assert!(!three[0].overlaps(&three[1]));
        assert!(!three[0].overlaps(&three[2]));

        // 3. Diagonal obstacle: picks larger non-overlapping expansion
        let mut diag = vec![
            VirtualMonitorRect {
                name: "a".into(),
                x: 0,
                y: 0,
                width: 400,
                height: 400,
                refresh_hz: 0,
            },
            VirtualMonitorRect {
                name: "b".into(),
                x: 600,
                y: 720,
                width: 1000,
                height: 720,
                refresh_hz: 0,
            },
        ];
        assert!(fill_gaps(&mut diag, 0, 3440, 1440));
        assert_eq!(
            (diag[0].x, diag[0].y, diag[0].width, diag[0].height),
            (0, 0, 3440, 720)
        );
        assert!(!diag[0].overlaps(&diag[1]));
    }

    #[test]
    fn clamp_to_physical_ignores_sub_minimum_physical_bounds() {
        let mut m = VirtualMonitorRect {
            name: "main".into(),
            x: 0,
            y: 0,
            width: 32,
            height: 32,
            refresh_hz: 0,
        };
        assert!(!clamp_to_physical(&mut m, 32, 32));
        assert_eq!((m.width, m.height), (32, 32));
    }

    #[test]
    fn split_deduplicates_colliding_generated_names() {
        let base = vec![
            VirtualMonitorRect {
                name: "main".into(),
                x: 0,
                y: 0,
                width: 1000,
                height: 1000,
                refresh_hz: 0,
            },
            VirtualMonitorRect {
                name: "main-left".into(),
                x: 1000,
                y: 0,
                width: 1000,
                height: 1000,
                refresh_hz: 0,
            },
        ];
        let (_, res) = split_monitor_in_list(&base, "main", SplitDirection::Vertical, 0.5, 4).unwrap();
        let names: Vec<&str> = res.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["main-left-2", "main-right", "main-left"]);
    }
}
