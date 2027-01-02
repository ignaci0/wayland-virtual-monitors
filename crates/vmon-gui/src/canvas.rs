use std::f64::consts::PI;

use gtk4::cairo;

use vmon_core::layout::format_aspect_ratio;

use crate::state::AppState;

pub fn compute_canvas_transform(area_w: f64, area_h: f64, st: &AppState) -> (f64, f64, f64) {
    let pad = 22.0;
    let avail_w = (area_w - 2.0 * pad).max(1.0);
    let avail_h = (area_h - 2.0 * pad).max(1.0);
    let scale = (avail_w / st.phys_width.max(1) as f64).min(avail_h / st.phys_height.max(1) as f64);
    let drawn_w = st.phys_width as f64 * scale;
    let drawn_h = st.phys_height as f64 * scale;
    let ox = (area_w - drawn_w) * 0.5;
    let oy = (area_h - drawn_h) * 0.5;
    (ox, oy, scale)
}

pub fn hit_test_canvas(area_w: f64, area_h: f64, cx: f64, cy: f64, st: &AppState) -> Option<usize> {
    let (ox, oy, scale) = compute_canvas_transform(area_w, area_h, st);
    for (i, m) in st.draft_monitors.iter().enumerate() {
        let rx = ox + m.x as f64 * scale;
        let ry = oy + m.y as f64 * scale;
        let rw = m.width as f64 * scale;
        let rh = m.height as f64 * scale;
        if cx >= rx && cx <= rx + rw && cy >= ry && cy <= ry + rh {
            return Some(i);
        }
    }
    None
}

pub fn rounded_rect(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -PI / 2.0, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, PI / 2.0);
    cr.arc(x + r, y + h - r, r, PI / 2.0, PI);
    cr.arc(x + r, y + r, r, PI, 3.0 * PI / 2.0);
    cr.close_path();
}

pub fn draw_layout_canvas(cr: &cairo::Context, area_w: f64, area_h: f64, st: &AppState) {
    let (ox, oy, scale) = compute_canvas_transform(area_w, area_h, st);
    let pw = st.phys_width as f64 * scale;
    let ph = st.phys_height as f64 * scale;

    cr.set_source_rgba(0.0, 0.0, 0.0, 0.14);
    let _ = cr.paint();

    rounded_rect(cr, ox - 3.0, oy - 3.0, pw + 6.0, ph + 6.0, 10.0);
    cr.set_source_rgba(0.14, 0.15, 0.18, 0.95);
    let _ = cr.fill_preserve();
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.16);
    cr.set_line_width(1.5);
    let _ = cr.stroke();

    for (i, m) in st.draft_monitors.iter().enumerate() {
        let rx = ox + m.x as f64 * scale + 3.0;
        let ry = oy + m.y as f64 * scale + 3.0;
        let rw = (m.width as f64 * scale - 6.0).max(8.0);
        let rh = (m.height as f64 * scale - 6.0).max(8.0);
        let is_selected = st.selected_idx == Some(i);

        rounded_rect(cr, rx, ry, rw, rh, 8.0);
        if is_selected {
            cr.set_source_rgba(0.208, 0.518, 0.894, 0.88);
        } else {
            cr.set_source_rgba(0.26, 0.28, 0.33, 0.92);
        }
        let _ = cr.fill_preserve();

        if is_selected {
            cr.set_source_rgba(0.60, 0.78, 1.0, 0.95);
            cr.set_line_width(2.0);
        } else {
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.20);
            cr.set_line_width(1.0);
        }
        let _ = cr.stroke();

        let _ = cr.save();
        rounded_rect(cr, rx, ry, rw, rh, 8.0);
        cr.clip();

        let cx = rx + rw * 0.5;
        let cy = ry + rh * 0.5;

        let line1 = format!("{}  {}", i + 1, m.name);
        let line2 = format!("{}×{}", m.width, m.height);
        let line3 = format_aspect_ratio(m.width, m.height);

        cr.set_source_rgb(1.0, 1.0, 1.0);
        cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
        cr.set_font_size(14.0);
        if let Ok(ext) = cr.text_extents(&line1) {
            cr.move_to(cx - ext.width() * 0.5, cy - 10.0);
            let _ = cr.show_text(&line1);
        }

        cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
        cr.set_font_size(12.0);
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.90);
        if let Ok(ext) = cr.text_extents(&line2) {
            cr.move_to(cx - ext.width() * 0.5, cy + 9.0);
            let _ = cr.show_text(&line2);
        }

        cr.set_font_size(11.0);
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.75);
        if let Ok(ext) = cr.text_extents(&line3) {
            cr.move_to(cx - ext.width() * 0.5, cy + 25.0);
            let _ = cr.show_text(&line3);
        }
        let _ = cr.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use vmon_core::config::VirtualMonitorRect;

    #[test]
    fn hit_test_canvas_selects_correct_monitor_pane() {
        let mut st = AppState::empty_with_config(PathBuf::from("/nonexistent.toml"));
        st.phys_width = 3440;
        st.phys_height = 1440;
        st.draft_monitors = vec![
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

        let (ox, oy, scale) = compute_canvas_transform(600.0, 230.0, &st);
        let left_mid_x = ox + 440.0 * scale;
        let right_mid_x = ox + 2000.0 * scale;
        let mid_y = oy + 720.0 * scale;

        assert_eq!(hit_test_canvas(600.0, 230.0, left_mid_x, mid_y, &st), Some(0));
        assert_eq!(hit_test_canvas(600.0, 230.0, right_mid_x, mid_y, &st), Some(1));
        assert_eq!(hit_test_canvas(600.0, 230.0, 2.0, 2.0, &st), None);
    }
}
