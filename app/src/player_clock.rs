use crate::{
    audio_engine::{AudioEngine, PlaybackStatus},
    metrics,
};
use gpui_kit::component::ActiveTheme;
use gpui_kit::{prelude::*, *};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

/// A separate entity so advancing playback never invalidates the result list.
pub struct PlayerClock {
    audio: AudioEngine,
    status: PlaybackStatus,
    sampled: Instant,
    frame_pending: bool,
}
impl PlayerClock {
    pub fn new(audio: AudioEngine) -> Self {
        Self {
            audio,
            status: PlaybackStatus::default(),
            sampled: Instant::now(),
            frame_pending: false,
        }
    }
    pub fn update_status(&mut self, status: PlaybackStatus, cx: &mut Context<Self>) {
        let changed = self.status.id != status.id
            || self.status.playing != status.playing
            || self.status.generation != status.generation
            || self.status.seconds != status.seconds
            || (self.status.position - status.position).abs() > 0.015;
        if changed {
            self.status = status;
            self.sampled = Instant::now();
            cx.notify();
        }
    }
}
impl Render for PlayerClock {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        metrics::count("player_clock_renders");
        let mut position = self.status.position;
        if self.status.playing {
            position += self.sampled.elapsed().as_secs_f64().min(0.15);
            if !self.frame_pending {
                self.frame_pending = true;
                let clock = cx.entity().downgrade();
                window.on_next_frame(move |_, cx| {
                    let _ = clock.update(cx, |view, cx| {
                        view.frame_pending = false;
                        if view.status.playing {
                            cx.notify();
                        }
                    });
                });
            }
        }
        if self.status.seconds > 0. {
            position = position.min(self.status.seconds);
        }
        let fraction = if self.status.seconds > 0. {
            (position / self.status.seconds).clamp(0., 1.) as f32
        } else {
            0.
        };
        let p = crate::ui::palette(!cx.theme().is_dark());
        let bounds_out = Arc::new(Mutex::new(Bounds::default()));
        let click_bounds = bounds_out.clone();
        let audio = self.audio.clone();
        div()
            .flex_1()
            .min_w_0()
            .h(px(42.))
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .id("audition-progress")
                    .h(px(16.))
                    .w_full()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                *bounds_out.lock().unwrap() = bounds;
                            },
                            move |bounds, _, window, _| {
                                let rail = Bounds::new(
                                    point(bounds.origin.x, bounds.origin.y + px(6.)),
                                    size(bounds.size.width, px(4.)),
                                );
                                window.paint_quad(fill(rail, p.line));
                                window.paint_quad(fill(
                                    Bounds::new(
                                        rail.origin,
                                        size(rail.size.width * fraction, rail.size.height),
                                    ),
                                    p.accent,
                                ));
                            },
                        )
                        .size_full(),
                    )
                    .on_mouse_down(MouseButton::Left, move |event, _, _| {
                        let bounds = *click_bounds.lock().unwrap();
                        let width = f32::from(bounds.size.width);
                        if width > 0. {
                            audio.seek(
                                (f32::from(event.position.x - bounds.origin.x) / width) as f64,
                            );
                        }
                    }),
            )
            .child(
                div()
                    .flex()
                    .justify_between()
                    .h(px(22.))
                    .items_center()
                    .font_family("Bahnschrift")
                    .text_size(px(12.))
                    .line_height(px(20.))
                    .text_color(cx.theme().muted_foreground)
                    .child(sound_library_core::audio::format_duration(position))
                    .child(sound_library_core::audio::format_duration(
                        self.status.seconds,
                    )),
            )
    }
}
