use gpui_kit::{prelude::*, *};
use sound_library_core::library::WaveformRecord;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Default)]
pub(crate) struct ProgressTarget {
    pub bounds: Bounds<Pixels>,
    pub clip: Bounds<Pixels>,
}

/// Only genuine cached signed peaks enter the native renderer.
pub fn envelope(
    record: Option<Arc<WaveformRecord>>,
    light: bool,
    bounds_out: Arc<Mutex<Bounds<Pixels>>>,
) -> impl IntoElement {
    let available = record.is_some();
    let p = crate::ui::palette(light);
    div()
        .relative()
        .w_full()
        .h(px(42.))
        .child(
            canvas(
                move |bounds, _, _| {
                    *bounds_out.lock().unwrap() = bounds;
                },
                move |bounds, _, window, _| {
                    let tone = p.waveform_unplayed;
                    let middle = bounds.origin.y + bounds.size.height / 2.;
                    window.paint_quad(fill(
                        Bounds::new(
                            point(bounds.origin.x, middle),
                            size(bounds.size.width, px(1.)),
                        ),
                        p.soft_line,
                    ));
                    for tick in 1..4 {
                        let x = bounds.origin.x + bounds.size.width * (tick as f32 / 4.);
                        window.paint_quad(fill(
                            Bounds::new(point(x, middle - px(3.)), size(px(1.), px(6.))),
                            p.line,
                        ));
                    }
                    let Some(record) = &record else {
                        return;
                    };
                    if let Some(mut path) =
                        GEOMETRY.with(|cache| cache.borrow_mut().get(record, bounds.size))
                    {
                        path.bounds.origin += bounds.origin;
                        for vertex in &mut path.vertices {
                            vertex.xy_position += bounds.origin;
                        }
                        window.paint_path(path, tone);
                    }
                },
            )
            .size_full(),
        )
        .when(!available, |wave| {
            wave.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .px_2()
                            .rounded_sm()
                            .text_size(px(11.))
                            .text_color(p.muted)
                            .bg(p.panel)
                            .child("暂无波形"),
                    ),
            )
        })
}

/// Paint the cached envelope under a clipped mask so playback advances color
/// across already cached peaks without rebuilding waveform geometry.
pub(crate) fn paint_played(
    record: &Arc<WaveformRecord>,
    target: ProgressTarget,
    fraction: f32,
    light: bool,
    window: &mut Window,
) {
    let played_width = target.bounds.size.width * fraction.clamp(0., 1.);
    if played_width <= px(0.) || target.bounds.size.height <= px(0.) {
        return;
    }
    let Some(mut path) = GEOMETRY.with(|cache| cache.borrow_mut().get(record, target.bounds.size))
    else {
        return;
    };
    path.bounds.origin += target.bounds.origin;
    for vertex in &mut path.vertices {
        vertex.xy_position += target.bounds.origin;
    }
    let mask = gpui::ContentMask {
        bounds: Bounds::new(
            target.bounds.origin,
            size(played_width, target.bounds.size.height),
        )
        .intersect(&target.clip),
    };
    if mask.bounds.size.width > px(0.) {
        window.with_content_mask(Some(mask), |window| {
            window.paint_path(path, crate::ui::palette(light).played_wave);
        });
    }
}

fn build_geometry(record: &WaveformRecord, size: Size<Pixels>) -> Option<Path<Pixels>> {
    let bounds = Bounds::new(point(px(0.), px(0.)), size);
    let count = record.waveform_min.len().min(record.waveform_max.len());
    if count == 0 {
        return None;
    }
    let gain = record
        .waveform_min
        .iter()
        .zip(&record.waveform_max)
        .map(|(a, b)| a.abs().max(b.abs()))
        .fold(0.01, f32::max);
    let width = f32::from(bounds.size.width).max(1.);
    // Cached peaks already bound the horizontal detail. Avoid adding
    // redundant vertices on wide screens during every playback frame.
    let columns = (width as usize).max(1).min(count);
    let x_step = width / columns.saturating_sub(1).max(1) as f32;
    let height = f32::from(bounds.size.height).max(4.);
    let mut shape = PathBuilder::fill();
    crate::metrics::count("waveform_geometry_builds");
    for column in 0..columns {
        let start = column * count / columns;
        let end = ((column + 1) * count / columns).max(start + 1).min(count);
        let high = record.waveform_max[start.min(count - 1)..end]
            .iter()
            .copied()
            .fold(0., f32::max);
        let p = point(
            px(0.) + px(column as f32 * x_step),
            (bounds.size.height / 2.) - px(high / gain * (height - 6.) / 2.),
        );
        if column == 0 {
            shape.move_to(p);
        } else {
            shape.line_to(p);
        }
    }
    for column in (0..columns).rev() {
        let start = column * count / columns;
        let end = ((column + 1) * count / columns).max(start + 1).min(count);
        let low = record.waveform_min[start.min(count - 1)..end]
            .iter()
            .copied()
            .fold(0., f32::min);
        shape.line_to(point(
            px(0.) + px(column as f32 * x_step),
            (bounds.size.height / 2.) - px(low / gain * (height - 6.) / 2.),
        ));
    }
    shape.close();
    shape.build().ok()
}

struct Entry {
    source: std::sync::Weak<WaveformRecord>,
    size: Size<Pixels>,
    path: Path<Pixels>,
    used: u64,
    bytes: usize,
}
#[derive(Default)]
struct GeometryCache {
    entries: std::collections::HashMap<i64, Entry>,
    stamp: u64,
    bytes: usize,
}
const GEOMETRY_BUDGET: usize = 16 * 1024 * 1024;
thread_local! { static GEOMETRY: std::cell::RefCell<GeometryCache> = std::cell::RefCell::new(GeometryCache::default()); }
impl GeometryCache {
    fn get(&mut self, record: &Arc<WaveformRecord>, size: Size<Pixels>) -> Option<Path<Pixels>> {
        self.stamp += 1;
        if let Some(entry) = self.entries.get_mut(&record.id) {
            if entry.size == size && entry.source.ptr_eq(&Arc::downgrade(record)) {
                entry.used = self.stamp;
                crate::metrics::count("waveform_geometry_hits");
                return Some(entry.path.clone());
            }
        }
        let started = std::time::Instant::now();
        let path = build_geometry(record, size)?;
        crate::metrics::elapsed("waveform_geometry", started);
        let bytes = path.vertices.capacity() * std::mem::size_of::<PathVertex<Pixels>>() + 256;
        if let Some(old) = self.entries.remove(&record.id) {
            self.bytes -= old.bytes;
        }
        while self.bytes + bytes > GEOMETRY_BUDGET || self.entries.len() >= 256 {
            let victim = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(id, _)| *id);
            if let Some(victim) = victim {
                self.bytes -= self.entries.remove(&victim).unwrap().bytes;
            } else {
                break;
            }
        }
        if bytes <= GEOMETRY_BUDGET {
            self.bytes += bytes;
            self.entries.insert(
                record.id,
                Entry {
                    source: Arc::downgrade(record),
                    size,
                    path: path.clone(),
                    used: self.stamp,
                    bytes,
                },
            );
        }
        Some(path)
    }
}
pub fn cache_bytes() -> usize {
    GEOMETRY.with(|c| c.borrow().bytes)
}

#[cfg(test)]
mod tests {
    use super::{GEOMETRY_BUDGET, GeometryCache};
    use gpui_kit::{px, size};
    use sound_library_core::library::WaveformRecord;
    use std::sync::Arc;
    fn record(id: i64) -> Arc<WaveformRecord> {
        Arc::new(WaveformRecord {
            id,
            seconds: 1.,
            duration: "00:01".into(),
            waveform_min: vec![-0.2, -0.8, -0.4, -0.1],
            waveform_max: vec![0.3, 0.6, 0.4, 0.1],
            waveform_points: 4,
            sample_rate: Some(48000),
            channels: Some(2),
            status: "ready".into(),
            error: None,
        })
    }
    #[test]
    fn geometry_survives_repaint_but_invalidates_for_new_source_and_size() {
        let mut cache = GeometryCache::default();
        let first = record(7);
        cache.get(&first, size(px(300.), px(38.))).unwrap();
        let bytes = cache.bytes;
        cache.get(&first, size(px(300.), px(38.))).unwrap();
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.bytes, bytes);
        let replaced = record(7);
        cache.get(&replaced, size(px(600.), px(38.))).unwrap();
        let entry = &cache.entries[&7];
        assert!(entry.source.ptr_eq(&Arc::downgrade(&replaced)));
        assert_eq!(entry.size.width, px(600.));
    }
    #[test]
    fn geometry_cache_remains_bounded_while_browsing_many_files() {
        let mut cache = GeometryCache::default();
        for id in 0..1000 {
            cache.get(&record(id), size(px(800.), px(38.))).unwrap();
        }
        assert!(cache.entries.len() <= 256);
        assert!(cache.bytes <= GEOMETRY_BUDGET);
        assert!(!cache.entries.contains_key(&0));
    }
}
