use crate::{
    audio_engine::{AudioClip, AudioEngine, PlaybackStatus},
    file_gesture::FileGesture,
    platform,
    play_queue::PlayQueue,
    preferences::{AuditionMode, Preferences},
    results::{PAGE_SIZE, ResultPages},
    search_history::{self, HistoryMenu},
    ui, waveform,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::dialog::Confirm;
use gpui_kit::component::{
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    menu::{ContextMenuExt, PopupMenu, PopupMenuItem},
    popover::Popover,
    scroll::ScrollableElement,
    slider::{Slider, SliderEvent, SliderState, SliderValue},
    table::{Column, ColumnSort, DataTable, TableDelegate, TableEvent, TableState},
    *,
};
use gpui_kit::{prelude::*, *};
use sound_library_core::{
    NativeLibrary,
    library::{
        IndexErrorRecord, LibraryFolder, LibraryInfo, MetadataWarmupProgress, SearchRequest,
        SearchResponse, TagSummary, TrackRecord, WaveformRecord,
    },
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

gpui_kit::actions!(
    sound_library,
    [
        TogglePlayback,
        FocusSearch,
        PreviousTrack,
        NextTrack,
        ClearSearch
    ]
);

#[derive(Clone)]
struct FolderRow {
    folder: LibraryFolder,
    depth: usize,
}

#[derive(Clone, Copy)]
enum FirstSearchPage {
    Pending(Instant),
    Ready(Instant),
}

fn sequence_badge(index: usize, light: bool) -> impl IntoElement {
    let palette = ui::palette(light);
    div()
        .min_w(px(28.))
        .h(px(22.))
        .px_1()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .border_1()
        .border_color(palette.soft_line)
        .bg(palette.raised)
        .font_family("Bahnschrift")
        .text_size(px(11.))
        .text_color(palette.muted)
        .child(number(index as i64 + 1))
}

fn search_ancestor_expansion_ids(
    matching: &[LibraryFolder],
    roots: &[LibraryFolder],
) -> HashSet<String> {
    let mut expanded = HashSet::new();
    for matched in matching {
        let mut path = matched.path.clone();
        let mut direct = true;
        loop {
            if path.is_empty() {
                break;
            }
            if !direct {
                expanded.insert(format!("match:{path}"));
            }
            let is_root = roots.iter().any(|root| {
                sound_library_core::path_identity::canonical_compare_key(std::path::Path::new(
                    &root.path,
                )) == sound_library_core::path_identity::canonical_compare_key(
                    std::path::Path::new(&path),
                )
            });
            if is_root {
                break;
            }
            let Some((parent, _)) = path.rsplit_once('/') else {
                break;
            };
            path = parent.to_string();
            direct = false;
            if path.ends_with(':') || path == "//?" {
                break;
            }
        }
    }
    expanded
}

fn request_folder(query: &str, scope: &str, selected_directory: Option<&str>) -> String {
    if !query.is_empty() && selected_directory.is_none() {
        "all".into()
    } else if scope.is_empty() {
        "all".into()
    } else {
        scope.to_string()
    }
}

#[derive(Default)]
struct WaveStore {
    records: HashMap<i64, Arc<WaveformRecord>>,
    lru: VecDeque<i64>,
    loading: HashSet<i64>,
    failed: HashMap<i64, Instant>,
}
impl WaveStore {
    fn insert(&mut self, record: WaveformRecord) {
        let id = record.id;
        self.loading.remove(&id);
        self.failed.remove(&id);
        self.lru.retain(|item| *item != id);
        self.lru.push_back(id);
        self.records.insert(id, Arc::new(record));
        while self.records.len() > 512 {
            if let Some(id) = self.lru.pop_front() {
                self.records.remove(&id);
            }
        }
    }
}

struct WaveformProgress {
    id: i64,
    audio: AudioEngine,
    status: PlaybackStatus,
    sampled: Instant,
    record: Arc<WaveformRecord>,
    bounds: Arc<Mutex<Bounds<Pixels>>>,
    light: bool,
    frame_pending: bool,
}
impl Render for WaveformProgress {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let latest = self.audio.status();
        let status_changed = latest.id != self.status.id
            || latest.generation != self.status.generation
            || latest.playing != self.status.playing
            || latest.loading != self.status.loading
            || latest.ended != self.status.ended
            || latest.seconds != self.status.seconds
            || (latest.position - self.status.position).abs() > 0.005;
        if status_changed {
            self.status = latest;
            self.sampled = Instant::now();
        }
        let current = self.status.id == Some(self.id);
        if current && self.status.playing && !self.frame_pending {
            self.frame_pending = true;
            let progress = cx.entity().downgrade();
            window.on_next_frame(move |_, cx| {
                let _ = progress.update(cx, |view, cx| {
                    view.frame_pending = false;
                    if view.status.playing {
                        cx.notify();
                    }
                });
            });
        }
        let fraction = playback_fraction(&self.status, self.id, self.sampled.elapsed());
        let record = self.record.clone();
        let bounds = self.bounds.clone();
        let light = self.light;
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                if current {
                    let bounds = *bounds.lock().unwrap();
                    waveform::paint_played(
                        &record,
                        waveform::ProgressTarget {
                            bounds,
                            clip: window.content_mask().bounds,
                        },
                        fraction,
                        light,
                        window,
                    );
                }
            },
        )
        .absolute()
        .inset_0()
        .size_full()
    }
}

pub struct TrackData {
    owner: WeakEntity<Workspace>,
    pages: Arc<ResultPages>,
    waves: Arc<Mutex<WaveStore>>,
    widths: [f32; 4],
    tag_editor_id: Option<i64>,
    loading: bool,
    has_more: bool,
    selected: Option<i64>,
    playback_id: Option<i64>,
    audio: AudioEngine,
    light: bool,
    sort_column: Option<(usize, ColumnSort)>,
    first_paint: Option<Instant>,
}
impl TableDelegate for TrackData {
    fn columns_count(&self, _: &App) -> usize {
        4
    }
    fn rows_count(&self, _: &App) -> usize {
        self.pages.row_count()
    }
    fn column(&self, index: usize, _: &App) -> Column {
        let (key, label) = match index {
            0 => ("name", "素材名称"),
            1 => ("waveform", "波形"),
            2 => ("duration", "时长"),
            _ => ("tags", "标签"),
        };
        let mut column = Column::new(key, label).width(px(self.widths[index]));
        column.movable = false;
        if index == 0 || index == 2 {
            column.sort = Some(
                self.sort_column
                    .filter(|(col, _)| *col == index)
                    .map(|(_, sort)| sort)
                    .unwrap_or(ColumnSort::Default),
            );
        }
        if index == 2 {
            column.align = TextAlign::Center;
        }
        column
    }
    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: PopupMenu,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        let Some(track) = self.pages.get(row_ix) else {
            return menu;
        };
        let Some(path) = track.source_path.clone() else {
            return menu.item(PopupMenuItem::new("在资源管理器中打开").disabled(true));
        };
        let owner = self.owner.clone();
        menu.item(
            PopupMenuItem::new("在资源管理器中打开")
                .icon(IconName::FolderOpen)
                .on_click(move |_, _, cx| {
                    let _ = owner.update(cx, |app, cx| app.reveal_path(path.clone(), cx));
                }),
        )
    }
    fn loading(&self, _: &App) -> bool {
        self.loading && self.pages.resident_count() == 0
    }
    fn has_more(&self, _: &App) -> bool {
        false
    }
    fn load_more(&mut self, _: &mut Window, cx: &mut Context<TableState<Self>>) {
        self.loading = true;
        let owner = self.owner.clone();
        cx.defer(move |cx| {
            let _ = owner.update(cx, |app, cx| app.load_more(cx));
        });
    }
    fn visible_rows_changed(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let owner = self.owner.clone();
        cx.defer(move |cx| {
            let _ = owner.update(cx, |app, cx| app.viewport(range, cx));
        });
    }
    fn perform_sort(
        &mut self,
        index: usize,
        sort: ColumnSort,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        self.sort_column = Some((index, sort));
        let owner = self.owner.clone();
        cx.defer(move |cx| {
            let _ = owner.update(cx, |app, cx| {
                app.sort = if sort == ColumnSort::Default {
                    "relevance"
                } else if index == 2 {
                    "duration"
                } else {
                    "name"
                }
                .into();
                app.descending = matches!(sort, ColumnSort::Descending);
                app.query_new(cx);
            });
        });
    }
    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_4()
            .child(ui::studio_mark(64., self.light))
            .child(
                div()
                    .text_size(px(21.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("搜索素材，或选择左侧文件夹"),
            )
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(cx.theme().muted_foreground)
                    .child("输入文件名查找声音，选中素材后即可试听"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(ui::chip("Enter 搜索", self.light))
                    .child(ui::chip("波形定位", self.light))
                    .child(ui::chip("↑↓ 切歌", self.light))
                    .child(ui::chip("拖入剪辑软件", self.light)),
            )
    }
    fn render_td(
        &mut self,
        index: usize,
        column: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(track) = self.pages.get(index).cloned() else {
            return div()
                .size_full()
                .flex()
                .items_center()
                .text_size(px(13.))
                .opacity(0.6)
                .child(if column == 0 { "正在加载…" } else { "" })
                .into_any_element();
        };
        if let Some(start) = self.first_paint.take() {
            crate::metrics::elapsed("search_first_row_render", start);
        }
        let owner = self.owner.clone();
        let id = track.id;
        let record = self.waves.lock().unwrap().records.get(&id).cloned();
        match column {
            0 => {
                let name = track.name.clone();
                let extension = track.file_type.clone();
                let p = ui::palette(self.light);
                let folder = track
                    .folder
                    .rsplit(['/', '\\'])
                    .next()
                    .filter(|value| !value.is_empty())
                    .unwrap_or("素材库")
                    .to_string();
                let detail = if track.tags.is_empty() {
                    folder
                } else {
                    format!("{} · {}", folder, track.tags.join(" / "))
                };
                let playing_owner = owner.clone();
                let drag_owner = owner.clone();
                let name_drag_owner = owner.clone();
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .gap_2()
                    .child(
                        div()
                            .w(px(3.))
                            .h(px(34.))
                            .flex_shrink_0()
                            .rounded_full()
                            .when(self.selected == Some(id), |stripe| stripe.bg(p.accent)),
                    )
                    .child(sequence_badge(index, self.light))
                    .child(
                        Button::new(("row-play", index))
                            .accessibility_label("播放素材")
                            .icon(IconName::Play)
                            .outline()
                            .h(px(30.))
                            .w(px(30.))
                            .rounded_md()
                            .small()
                            .on_click(move |_, _, cx| {
                                let _ = playing_owner.update(cx, |app, cx| app.play_id(id, 0., cx));
                            }),
                    )
                    .child(
                        div()
                            .id(("track-name-drag", index))
                            .cursor_grab()
                            .on_mouse_down(MouseButton::Left, move |event, _, cx| {
                                let _ = name_drag_owner
                                    .update(cx, |app, cx| app.arm_drag(id, event.position, cx));
                            })
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .text_size(px(16.))
                                    .text_ellipsis()
                                    .when(self.selected == Some(id), |name| {
                                        name.font_weight(FontWeight::SEMIBOLD)
                                    })
                                    .child(name),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(p.muted)
                                    .text_ellipsis()
                                    .child(detail),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_1()
                            .py(px(2.))
                            .rounded_sm()
                            .font_family("Bahnschrift")
                            .text_size(px(10.))
                            .text_color(p.amber)
                            .child(extension),
                    )
                    .child(
                        Button::new(("row-drag", index))
                            .accessibility_label("拖出原始文件")
                            .icon(IconName::GripVertical)
                            .ghost()
                            .small()
                            .tooltip("按住拖入达芬奇或 Premiere Pro")
                            .on_mouse_down(MouseButton::Left, move |event, _, cx| {
                                let _ = drag_owner
                                    .update(cx, |app, cx| app.arm_drag(id, event.position, cx));
                            }),
                    )
                    .into_any_element()
            }
            1 => {
                let bounds = Arc::new(Mutex::new(Bounds::default()));
                let click_bounds = bounds.clone();
                let hover_bounds = bounds.clone();
                let click_owner = owner.clone();
                let exit_owner = owner.clone();
                let progress_layer = if self.playback_id == Some(id) {
                    record.clone().map(|record| {
                        cx.new(|_| WaveformProgress {
                            id,
                            audio: self.audio.clone(),
                            status: self.audio.status(),
                            sampled: Instant::now(),
                            record,
                            bounds: bounds.clone(),
                            light: self.light,
                            frame_pending: false,
                        })
                    })
                } else {
                    None
                };
                div()
                    .id(("waveform", index))
                    .size_full()
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .child(waveform::envelope(record, self.light, bounds))
                    .when_some(progress_layer, |cell, layer| cell.relative().child(layer))
                    .on_mouse_down(MouseButton::Left, move |event, _, cx| {
                        let bounds = *click_bounds.lock().unwrap();
                        let _ = click_owner.update(cx, |app, cx| {
                            app.arm_waveform_drag(id, event.position, bounds, cx);
                        });
                        cx.stop_propagation();
                    })
                    .on_mouse_move(move |event, _, cx| {
                        let fraction = fraction_at(event.position, *hover_bounds.lock().unwrap());
                        let _ = owner.update(cx, |app, cx| app.hover_id(id, fraction, cx));
                    })
                    .on_hover(move |hovered, _, cx| {
                        if !hovered {
                            let _ = exit_owner.update(cx, |app, cx| app.stop_hover(id, cx));
                        }
                    })
                    .into_any_element()
            }
            2 => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .font_family("Bahnschrift")
                .text_size(px(14.))
                .child(
                    record
                        .as_ref()
                        .map(|r| r.duration.clone())
                        .unwrap_or_else(|| track.duration.clone()),
                )
                .into_any_element(),
            _ => tag_editor_popover(
                id,
                index,
                track.name.clone(),
                track.tags.clone(),
                self.light,
                self.tag_editor_id == Some(id),
                self.owner.clone(),
            ),
        }
    }
}

fn fraction_at(point: Point<Pixels>, bounds: Bounds<Pixels>) -> f64 {
    let width = f32::from(bounds.size.width);
    if width <= 0. {
        return 0.;
    }
    ((f32::from(point.x - bounds.origin.x) / width) as f64).clamp(0., 1.)
}

fn playback_fraction(status: &PlaybackStatus, id: i64, elapsed: Duration) -> f32 {
    if status.id == Some(id) && status.seconds > 0. {
        let position = status.position
            + if status.playing {
                elapsed.as_secs_f64().min(0.15)
            } else {
                0.
            };
        (position / status.seconds).clamp(0., 1.) as f32
    } else {
        0.
    }
}

fn parse_tags(value: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    value
        .split([',', '，', ';', '；', '\n', '\r'])
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .filter_map(|tag| {
            let key = tag.to_lowercase();
            seen.insert(key).then(|| tag.to_string())
        })
        .collect()
}

fn tag_editor_popover(
    id: i64,
    index: usize,
    name: String,
    tags: Vec<String>,
    light: bool,
    open: bool,
    owner: WeakEntity<Workspace>,
) -> AnyElement {
    let palette = ui::palette(light);
    let tooltip = if tags.is_empty() {
        "点击添加标签".to_string()
    } else {
        format!("标签：{}", tags.join("、"))
    };
    let content_owner = owner.clone();
    let save_owner = owner.clone();
    let cancel_owner = owner.clone();
    Popover::new(("tag-editor", index))
        .trigger(
            Button::new(("tag-editor-trigger", index))
                .ghost()
                .accessibility_label(format!("编辑 {} 的标签", name))
                .tooltip(tooltip)
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .justify_start()
                        .flex_wrap()
                        .gap_1()
                        .when(tags.is_empty(), |row| {
                            row.child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(palette.muted)
                                    .child("＋ 添加标签"),
                            )
                        })
                        .children(tags.iter().take(3).map(|tag| ui::chip(tag.clone(), light)))
                        .when(tags.len() > 3, |row| {
                            row.child(ui::chip(format!("+{}", tags.len() - 3), light))
                        }),
                )
                .w_full()
                .h_full(),
        )
        .open(open)
        .on_open_change(move |opened, window, cx| {
            let _ = owner.update(cx, |app, cx| {
                if *opened {
                    app.open_tag_editor(id, window, cx);
                } else if !app.tag_edit_saving && app.tag_editor_id == Some(id) {
                    app.cancel_tag_editor(cx);
                }
            });
        })
        .w(px(340.))
        .appearance(false)
        .offset(px(6.))
        .content(move |_, _, cx| {
            let Some(workspace) = content_owner.upgrade() else {
                return div().into_any_element();
            };
            let (draft, error, saving, input) = {
                let app = workspace.read(cx);
                (
                    if app.tag_editor_id == Some(id) {
                        app.tag_edit_draft.clone()
                    } else {
                        tags.clone()
                    },
                    if app.tag_editor_id == Some(id) {
                        app.tag_edit_error.clone()
                    } else {
                        None
                    },
                    app.tag_edit_saving && app.tag_editor_id == Some(id),
                    app.tag_input.clone(),
                )
            };
            let key_owner = content_owner.clone();
            let confirm_owner = content_owner.clone();
            let cancel = cancel_owner.clone();
            let save = save_owner.clone();
            div()
                .w(px(340.))
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .bg(cx.theme().popover)
                .border_1()
                .border_color(cx.theme().border)
                .rounded_lg()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(14.))
                                .child("素材标签"),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(palette.muted)
                                .child("Enter 添加 · Ctrl+Enter 保存"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .max_h(px(108.))
                        .overflow_y_scrollbar()
                        .when(draft.is_empty(), |row| {
                            row.child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(palette.muted)
                                    .py_1()
                                    .child("尚未添加标签"),
                            )
                        })
                        .children(draft.iter().enumerate().map(|(tag_index, tag)| {
                            let remove_owner = content_owner.clone();
                            div()
                                .id(("tag-draft-chip", tag_index))
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(ui::chip(tag.clone(), light))
                                .child(
                                    Button::new(("remove-tag-draft", tag_index))
                                        .ghost()
                                        .small()
                                        .icon(IconName::X)
                                        .accessibility_label(format!("移除标签 {tag}"))
                                        .on_click(move |_, _, cx| {
                                            let _ = remove_owner.update(cx, |app, cx| {
                                                app.remove_tag_draft(id, tag_index, cx)
                                            });
                                        }),
                                )
                        })),
                )
                .child(
                    Input::new(&input)
                        .with_size(gpui_kit::component::Size::Medium)
                        .w_full(),
                )
                .when_some(error, |col, error| {
                    col.child(
                        div()
                            .text_size(px(12.))
                            .text_color(palette.amber)
                            .child(error),
                    )
                })
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new(("tag-edit-cancel", index))
                                .outline()
                                .small()
                                .label("取消")
                                .disabled(saving)
                                .on_click(move |_, _, cx| {
                                    let _ = cancel.update(cx, |app, cx| app.cancel_tag_editor(cx));
                                }),
                        )
                        .child(
                            Button::new(("tag-edit-save", index))
                                .primary()
                                .small()
                                .label(if saving {
                                    "正在保存…"
                                } else {
                                    "保存标签"
                                })
                                .disabled(saving)
                                .on_click(move |_, window, cx| {
                                    let _ = save
                                        .update(cx, |app, cx| app.save_tag_editor(id, window, cx));
                                }),
                        ),
                )
                .on_key_down(move |event, window, cx| {
                    let _ =
                        key_owner.update(cx, |app, cx| app.tag_editor_keys(id, event, window, cx));
                })
                .on_action(move |_: &Confirm, window, cx| {
                    let _ = confirm_owner.update(cx, |app, cx| app.add_tag_input(id, window, cx));
                    cx.stop_propagation();
                })
                .into_any_element()
        })
        .into_any_element()
}

pub struct Workspace {
    backend: Option<NativeLibrary>,
    body: Entity<WorkspaceBody>,
    pub info: Option<LibraryInfo>,
    search: Entity<InputState>,
    table: Entity<TableState<TrackData>>,
    volume_slider: Entity<SliderState>,
    tag_input: Entity<InputState>,
    tag_editor_id: Option<i64>,
    tag_edit_draft: Vec<String>,
    tag_edit_error: Option<String>,
    tag_edit_saving: bool,
    player_clock: Entity<crate::player_clock::PlayerClock>,
    playing_track: Option<Arc<TrackRecord>>,
    roots: Vec<LibraryFolder>,
    children: HashMap<String, Vec<LibraryFolder>>,
    expanded: HashSet<String>,
    matching: Vec<LibraryFolder>,
    pub rows: Vec<Arc<TrackRecord>>,
    pages: ResultPages,
    viewport_range: Range<usize>,
    page_requests: VecDeque<usize>,
    active_page: Option<(u64, usize)>,
    selected_index: Option<usize>,
    restore_row: Option<usize>,
    queue: Option<PlayQueue>,
    queue_version: u64,
    queue_serial: u64,
    waves: Arc<Mutex<WaveStore>>,
    pub prefs: Preferences,
    prefs_sender: mpsc::Sender<Preferences>,
    selected: Option<i64>,
    scope: String,
    selected_directory: Option<String>,
    directory_removal_pending: bool,
    directory_removal_status: Option<String>,
    query: String,
    first_search_page: Option<FirstSearchPage>,
    folder_cache: Option<Vec<FolderRow>>,
    matching_query: String,
    matching_result_query: String,
    total: i64,
    has_more: bool,
    cursor: Option<i64>,
    scope_version: u64,
    request_serial: u64,
    wave_serial: u64,
    wave_jobs: HashMap<u64, Vec<i64>>,
    visible_ids: Vec<i64>,
    decode_queue: VecDeque<i64>,
    active_decodes: usize,
    busy: bool,
    loading_more: bool,
    sort: String,
    descending: bool,
    favorites_only: bool,
    tag_filter: String,
    type_filter: Option<String>,
    tags: Vec<TagSummary>,
    errors: Vec<IndexErrorRecord>,
    warmup: MetadataWarmupProgress,
    pub message: String,
    audio: AudioEngine,
    min_seconds: Option<f64>,
    max_seconds: Option<f64>,
    metadata_status: Option<String>,
    pub playback: PlaybackStatus,
    hover_target: Option<i64>,
    hover_started: bool,
    hover_fraction: f64,
    hover_epoch: u64,
    hover_seek_pending: bool,
    pending_next: Option<(i64, usize)>,
    sidebar_resize: Option<(Pixels, f32)>,
    drag_candidate: Option<FileGesture>,
    drag_busy: bool,
    history_menu: HistoryMenu,
    history_scroll: ScrollHandle,
    search_bounds: Arc<Mutex<Bounds<Pixels>>>,
    storage_settings: Option<sound_library_core::storage::StorageSettings>,
    last_seek: Instant,
    last_ended: u64,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
    pub ready: bool,
    pub startup_ms: u128,
    started: Instant,
    aux_poll: Instant,
    auto_resumed: bool,
}

impl Workspace {
    fn choose_data_directory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择数据与缓存目录".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                if let Some(path) = paths.into_iter().next() {
                    let _ = this.update(cx, |app, cx| {
                        if let Some(backend) = app.backend.clone() {
                            app.busy = true;
                            app.message = "正在迁移索引与缓存…".into();
                            app.run(
                                cx,
                                move || backend.move_data(path),
                                |app, settings, cx| {
                                    app.busy = false;
                                    app.message = if settings.restart_required {
                                        "数据迁移完成，重新启动程序后生效".into()
                                    } else {
                                        "数据目录未改变".into()
                                    };
                                    cx.notify();
                                },
                            );
                        }
                    });
                }
            }
        })
        .detach();
    }
    fn remove_selected_root(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.directory_removal_pending {
            return;
        }
        let Some(path) = self.selected_directory.clone() else {
            return;
        };
        let name = self
            .roots
            .iter()
            .find(|root| root.path == path)
            .map(|root| root.name.clone())
            .unwrap_or_else(|| path.rsplit('/').next().unwrap_or("所选目录").to_string());
        let owner = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let owner = owner.clone();
            let path = path.clone();
            dialog
                .title(format!("移除 {name}？"))
                .description("移除此目录及子目录的索引、收藏和标注，保留原始文件。刷新不会重新加入已移除的子目录，重新添加同一目录可恢复索引。")
                .show_cancel(true)
                .ok_text("移除目录")
                .cancel_text("取消")
                .on_ok(move |_, window, cx| {
                    let _ = owner.update(cx, |app, cx| app.begin_directory_removal(path.clone(), window, cx));
                    // Returning true lets the modal host close exactly once.
                    true
                })
        });
    }
    fn begin_directory_removal(
        &mut self,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.directory_removal_pending {
            return;
        }
        let Some(backend) = self.backend.clone() else {
            self.directory_removal_status = Some("素材库尚未就绪，请稍后重试".into());
            cx.notify();
            return;
        };
        let name = self
            .roots
            .iter()
            .find(|root| root.path == path)
            .map(|root| root.name.clone())
            .unwrap_or_else(|| {
                path.rsplit(['/', '\\'])
                    .next()
                    .filter(|name| !name.is_empty())
                    .unwrap_or("素材目录")
                    .to_string()
            });
        self.directory_removal_pending = true;
        self.directory_removal_status = Some(format!("正在移除 {name}…"));
        let before = self.info.as_ref().map(|info| info.total_files).unwrap_or(0);
        cx.notify();
        let task = cx.background_executor().spawn(async move {
            let info = backend.remove_directory(path)?;
            Ok::<_, String>((info, backend.folders(None)?))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = cx.update(|window, cx| {
                let _ = this.update(cx, |app, cx| {
                    app.directory_removal_pending = false;
                    match result {
                        Ok((info, roots)) => {
                            app.stop_hover_any();
                            app.audio.stop();
                            app.queue = None;
                            app.playing_track = None;
                            app.selected = None;
                            app.selected_index = None;
                            app.directory_removal_status = Some(format!(
                                "已移除 {name}，{} 条索引；原始文件保留",
                                number(before.saturating_sub(info.total_files))
                            ));
                            app.info = Some(info);
                            app.roots = roots;
                            app.folder_cache = None;
                            app.children.clear();
                            app.expanded.clear();
                            app.scope.clear();
                            app.selected_directory = None;
                            app.query.clear();
                            app.matching_query.clear();
                            app.search
                                .update(cx, |input, cx| input.set_value("", window, cx));
                            app.invalidate_waves();
                            app.query_new(cx);
                        }
                        Err(error) => {
                            app.directory_removal_status = Some(format!("移除失败：{error}"));
                            app.message = format!("移除失败：{error}");
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }
    fn tag_management(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tags = self.tags.clone();
        let owner = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let mut content = div()
                .id("manage-tags-list")
                .max_h(px(480.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_2();
            if tags.is_empty() {
                content = content.child("选中素材后，在“标签 / 备注”中添加标签。");
            }
            for (index, tag) in tags.iter().enumerate() {
                let name = tag.tag.clone();
                let rename_name = name.clone();
                let rename_owner = owner.clone();
                let delete_owner = owner.clone();
                content = content.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().child(format!("{} · {}", name, tag.count)))
                        .child(
                            Button::new(("rename-tag", index))
                                .ghost()
                                .small()
                                .label("重命名")
                                .on_click(move |_, window, cx| {
                                    let _ = rename_owner.update(cx, |app, cx| {
                                        app.rename_tag_dialog(rename_name.clone(), window, cx)
                                    });
                                }),
                        )
                        .child(
                            Button::new(("delete-tag", index))
                                .ghost()
                                .small()
                                .label("删除")
                                .on_click(move |_, window, cx| {
                                    let owner = delete_owner.clone();
                                    let name = name.clone();
                                    window.open_alert_dialog(cx, move |alert, _, _| {
                                        let owner = owner.clone();
                                        let name = name.clone();
                                        alert
                                            .title("删除标签？")
                                            .description(format!("将从素材中移除标签 {name}。"))
                                            .show_cancel(true)
                                            .on_ok(move |_, _, cx| {
                                                let _ = owner.update(cx, |app, cx| {
                                                    if let Some(backend) = app.backend.clone() {
                                                        let name = name.clone();
                                                        app.run(
                                                            cx,
                                                            move || backend.delete_tag(name),
                                                            |app, _, cx| app.refresh_aux(cx),
                                                        );
                                                    }
                                                });
                                                true
                                            })
                                    });
                                }),
                        ),
                );
            }
            dialog.title("标签管理").width(px(560.)).child(content)
        });
    }
    fn rename_tag_dialog(&mut self, from: String, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx));
        input.update(cx, |input, cx| input.set_value(from.clone(), window, cx));
        let owner = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let input = input.clone();
            let owner = owner.clone();
            let from = from.clone();
            dialog
                .title("重命名标签")
                .width(px(480.))
                .child(Input::new(&input))
                .on_ok(move |_, _, cx| {
                    let to = input.read(cx).value().trim().to_string();
                    if to.is_empty() {
                        return false;
                    }
                    let _ = owner.update(cx, |app, cx| {
                        if let Some(backend) = app.backend.clone() {
                            let from = from.clone();
                            let to = to.clone();
                            app.run(
                                cx,
                                move || backend.rename_tag(from, to),
                                |app, _, cx| app.refresh_aux(cx),
                            );
                        }
                    });
                    true
                })
        });
    }
    fn filter_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let kind =
            cx.new(|cx| InputState::new(window, cx).placeholder("例如 wav / mp3；留空表示全部"));
        kind.update(cx, |input, cx| {
            input.set_value(self.type_filter.clone().unwrap_or_default(), window, cx)
        });
        let minimum = cx.new(|cx| InputState::new(window, cx).placeholder("最短秒数"));
        minimum.update(cx, |input, cx| {
            input.set_value(
                self.min_seconds.map(|v| v.to_string()).unwrap_or_default(),
                window,
                cx,
            )
        });
        let maximum = cx.new(|cx| InputState::new(window, cx).placeholder("最长秒数"));
        maximum.update(cx, |input, cx| {
            input.set_value(
                self.max_seconds.map(|v| v.to_string()).unwrap_or_default(),
                window,
                cx,
            )
        });
        let status = cx.new(|cx| InputState::new(window, cx).placeholder("all / ready / error"));
        status.update(cx, |input, cx| {
            input.set_value(
                self.metadata_status.clone().unwrap_or_else(|| "all".into()),
                window,
                cx,
            )
        });
        let owner = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let owner = owner.clone();
            let kind = kind.clone();
            let minimum = minimum.clone();
            let maximum = maximum.clone();
            let status = status.clone();
            dialog
                .title("筛选素材")
                .width(px(540.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child("文件类型")
                        .child(Input::new(&kind))
                        .child("时长范围（秒）")
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .child(Input::new(&minimum))
                                .child(Input::new(&maximum)),
                        )
                        .child("读取状态：all 全部 / ready 可读取 / error 读取失败")
                        .child(Input::new(&status)),
                )
                .button_props(
                    gpui_kit::component::dialog::DialogButtonProps::default()
                        .ok_text("应用筛选")
                        .cancel_text("取消"),
                )
                .on_ok(move |_, _, cx| {
                    let kind = kind
                        .read(cx)
                        .value()
                        .trim()
                        .trim_start_matches('.')
                        .to_lowercase();
                    let minimum = minimum
                        .read(cx)
                        .value()
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite() && *v >= 0.);
                    let maximum = maximum
                        .read(cx)
                        .value()
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite() && *v >= 0.);
                    if minimum.zip(maximum).is_some_and(|(a, b)| a > b) {
                        return false;
                    }
                    let status = status.read(cx).value().to_string();
                    let _ = owner.update(cx, |app, cx| {
                        app.type_filter = (!kind.is_empty()).then_some(kind);
                        app.min_seconds = minimum;
                        app.max_seconds = maximum;
                        app.metadata_status =
                            matches!(status.as_str(), "ready" | "error").then_some(status);
                        if app.query.is_empty() && app.scope.is_empty() {
                            app.scope = "all".into();
                        }
                        app.query_new(cx);
                    });
                    true
                })
        });
    }
    fn tags_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tags = self.tags.clone();
        let owner = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let all_owner = owner.clone();
            let mut content = div()
                .id("tag-choices")
                .flex()
                .flex_col()
                .gap_2()
                .max_h(px(420.))
                .overflow_y_scroll()
                .child(Button::new("tags-all").ghost().label("全部标签").on_click(
                    move |_, window, cx| {
                        let _ = all_owner.update(cx, |app, cx| {
                            app.tag_filter = "全部标签".into();
                            app.query_new(cx);
                        });
                        window.close_dialog(cx);
                    },
                ));
            for (index, tag) in tags.iter().enumerate() {
                let name = tag.tag.clone();
                let owner = owner.clone();
                content = content.child(
                    Button::new(("tag-filter", index))
                        .ghost()
                        .label(format!("{}  ·  {}", name, tag.count))
                        .on_click(move |_, window, cx| {
                            let _ = owner.update(cx, |app, cx| {
                                app.tag_filter = name.clone();
                                if app.scope.is_empty() && app.query.is_empty() {
                                    app.scope = "all".into();
                                }
                                app.query_new(cx);
                            });
                            window.close_dialog(cx);
                        }),
                );
            }
            dialog.title("按标签筛选").width(px(480.)).child(content)
        });
    }
    fn grid_view(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let columns = ((f32::from(window.viewport_size().width) - self.prefs.sidebar_width - 32.)
            / 360.)
            .floor()
            .max(1.) as usize;
        let row_count = self.pages.row_count().div_ceil(columns);
        uniform_list(
            "grid-materials",
            row_count,
            cx.processor(move |app, range: Range<usize>, _, cx| {
                let start = (range.start * columns).min(app.pages.row_count());
                let end = (range.end * columns).min(app.pages.row_count());
                app.viewport(start..end, cx);
                range
                    .map(|row| {
                        let mut cells = div().w_full().h(px(160.)).flex().gap_3().px_4().py_2();
                        for column in 0..columns {
                            let index = row * columns + column;
                            let Some(track) = app.pages.get(index).cloned() else {
                                cells = cells.child(
                                    div().flex_1().min_w_0().h_full().p_3().child("正在加载…"),
                                );
                                continue;
                            };
                            let id = track.id;
                            let record = app.waves.lock().unwrap().records.get(&id).cloned();
                            let owner = cx.entity().downgrade();
                            let play_owner = owner.clone();
                            let name_drag_owner = owner.clone();
                            let drag_owner = owner.clone();
                            let select_owner = owner.clone();
                            let wave_owner = owner.clone();
                            let reveal_owner = owner.clone();
                            let tag_owner = owner.clone();
                            let hover_owner = owner.clone();
                            let exit_owner = owner.clone();
                            let bounds = Arc::new(Mutex::new(Bounds::default()));
                            let click_bounds = bounds.clone();
                            let hover_bounds = bounds.clone();
                            let progress_layer = if app.playback.id == Some(id) {
                                record.clone().map(|record| {
                                    cx.new(|_| WaveformProgress {
                                        id,
                                        audio: app.audio.clone(),
                                        status: app.audio.status(),
                                        sampled: Instant::now(),
                                        record,
                                        bounds: bounds.clone(),
                                        light: app.prefs.light,
                                        frame_pending: false,
                                    })
                                })
                            } else {
                                None
                            };
                            cells = cells.child(
                                div()
                                    .id(("grid-card", index))
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .p_3()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(cx.theme().border)
                                    .bg(cx.theme().table)
                                    .flex()
                                    .flex_col()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                Button::new(("grid-play", index))
                                                    .ghost()
                                                    .small()
                                                    .icon(IconName::Play)
                                                    .on_click(move |_, _, cx| {
                                                        let _ = play_owner.update(cx, |app, cx| {
                                                            app.play_id(id, 0., cx)
                                                        });
                                                    }),
                                            )
                                            .child(sequence_badge(index, app.prefs.light))
                                            .child(
                                                div()
                                                    .id(("grid-name-drag", index))
                                                    .cursor_grab()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        move |event, _, cx| {
                                                            let _ = name_drag_owner.update(
                                                                cx,
                                                                |app, cx| {
                                                                    app.arm_drag(
                                                                        id,
                                                                        event.position,
                                                                        cx,
                                                                    )
                                                                },
                                                            );
                                                        },
                                                    )
                                                    .min_w_0()
                                                    .flex_1()
                                                    .text_size(px(15.))
                                                    .text_ellipsis()
                                                    .child(track.name.clone()),
                                            )
                                            .child(
                                                Button::new(("grid-drag", index))
                                                    .ghost()
                                                    .small()
                                                    .icon(IconName::GripVertical)
                                                    .accessibility_label("拖出原始文件")
                                                    .tooltip("按住拖入达芬奇或 Premiere Pro")
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        move |event, _, cx| {
                                                            let _ =
                                                                drag_owner.update(cx, |app, cx| {
                                                                    app.arm_drag(
                                                                        id,
                                                                        event.position,
                                                                        cx,
                                                                    )
                                                                });
                                                        },
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(("grid-wave", index))
                                            .w_full()
                                            .relative()
                                            .cursor_pointer()
                                            .child(waveform::envelope(
                                                record.clone(),
                                                app.prefs.light,
                                                bounds.clone(),
                                            ))
                                            .when_some(progress_layer, |wave, layer| {
                                                wave.child(layer)
                                            })
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                move |event, _, cx| {
                                                    let bounds = *click_bounds.lock().unwrap();
                                                    let _ = wave_owner.update(cx, |app, cx| {
                                                        app.arm_waveform_drag(
                                                            id,
                                                            event.position,
                                                            bounds,
                                                            cx,
                                                        );
                                                    });
                                                    cx.stop_propagation();
                                                },
                                            )
                                            .on_mouse_move(move |event, _, cx| {
                                                let fraction = fraction_at(
                                                    event.position,
                                                    *hover_bounds.lock().unwrap(),
                                                );
                                                let _ = hover_owner.update(cx, |app, cx| {
                                                    app.hover_id(id, fraction, cx)
                                                });
                                            })
                                            .on_hover(move |hovered, _, cx| {
                                                if !hovered {
                                                    let _ = exit_owner.update(cx, |app, cx| {
                                                        app.stop_hover(id, cx)
                                                    });
                                                }
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .justify_between()
                                            .text_size(px(12.))
                                            .text_color(cx.theme().muted_foreground)
                                            .child(track.file_type.clone())
                                            .child(
                                                record
                                                    .map(|r| r.duration.clone())
                                                    .unwrap_or_else(|| track.duration.clone()),
                                            ),
                                    )
                                    .child(tag_editor_popover(
                                        id,
                                        index,
                                        track.name.clone(),
                                        track.tags.clone(),
                                        app.prefs.light,
                                        app.tag_editor_id == Some(id),
                                        tag_owner,
                                    ))
                                    .on_click(move |_, _, cx| {
                                        let _ = select_owner.update(cx, |app, cx| {
                                            app.selected = Some(id);
                                            app.selected_index = app.pages.index_of(id);
                                            cx.notify();
                                        });
                                    })
                                    .context_menu(move |menu, _, _| {
                                        if let Some(path) = track.source_path.clone() {
                                            let owner = reveal_owner.clone();
                                            menu.item(
                                                PopupMenuItem::new("在资源管理器中打开")
                                                    .icon(IconName::FolderOpen)
                                                    .on_click(move |_, _, cx| {
                                                        let _ = owner.update(cx, |app, cx| {
                                                            app.reveal_path(path.clone(), cx)
                                                        });
                                                    }),
                                            )
                                        } else {
                                            menu.item(
                                                PopupMenuItem::new("在资源管理器中打开")
                                                    .disabled(true),
                                            )
                                        }
                                    }),
                            );
                        }
                        cells
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .size_full()
        .into_any_element()
    }
    #[cfg(feature = "diagnostics")]
    pub fn diagnostic_query(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |input, cx| {
            input.set_value(query.to_string(), window, cx)
        });
        self.submit(cx);
    }
    #[cfg(feature = "diagnostics")]
    pub fn diagnostic_focus_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
    }
    #[cfg(feature = "diagnostics")]
    pub fn diagnostic_fit_columns(&mut self, window: &Window, cx: &mut Context<Self>) {
        let available = f32::from(window.viewport_size().width) - self.prefs.sidebar_width - 50.;
        let name = (available * 0.34).clamp(300., 520.);
        self.prefs.column_widths = [name, (available - name - 290.).max(140.), 110., 180.];
        self.refresh_table(cx);
        cx.notify();
    }
    #[cfg(feature = "diagnostics")]
    pub fn diagnostic_report(&self, cx: &App) -> serde_json::Value {
        let waves = self.waves.lock().unwrap();
        let visible_cached = self
            .visible_ids
            .iter()
            .filter(|id| waves.records.contains_key(id))
            .count();
        let table_range = self.table.read(cx).visible_range().rows().clone();
        serde_json::json!({"ready":self.ready,"libraryFiles":self.info.as_ref().map(|i|i.total_files),"query":self.query,"matchingFiles":self.total,"loadedRows":self.pages.resident_count(),"resultRowCount":self.pages.row_count(),"activePage":self.active_page,"queueIndex":self.queue.as_ref().map(|q|q.current),"queueRows":self.queue.as_ref().map(|q|q.pages.resident_count()),"queueQuery":self.queue.as_ref().map(|q|q.request.query.clone()),"queueLoading":self.queue.as_ref().and_then(|q|q.loading),"sort":self.sort,"columnWidths":self.prefs.column_widths,"viewportRange":[self.viewport_range.start,self.viewport_range.end],"firstVisibleId":self.pages.get(self.viewport_range.start).map(|r|r.id),"firstTrackTags":self.pages.get(0).map(|r|r.tags.clone()),"residentWaveforms":waves.records.len(),"cachedVisibleWaveforms":visible_cached,"visibleRows":self.visible_ids.len(),"tableVisibleRows":[table_range.start,table_range.end],"waveJobs":self.wave_jobs.len(),"activeDecodes":self.active_decodes,"startupLibraryMs":self.startup_ms,"message":self.message,"playback":self.playback,"hoverOwned":self.hover_started,"selected":self.selected,"metrics":crate::metrics::report(),"waveformGeometryBytes":crate::waveform::cache_bytes(),"decodeBudget":sound_library_core::foreground::decode_budget().stats()})
    }
    #[cfg(feature = "diagnostics")]
    pub fn diagnostic_history_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prefs.search_history = vec!["水滴", "脚步", "衣物摩擦", "古风", "转场", "雨声"]
            .into_iter()
            .map(String::from)
            .collect();
        self.search
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.open_history(cx);
    }
    #[cfg(feature = "diagnostics")]
    pub fn diagnostic_interaction_report(&self, cx: &App) -> serde_json::Value {
        let folder_rows = self.folder_cache.as_ref().map(|rows| {
            rows.iter()
                .map(|row| {
                    serde_json::json!({
                        "name": row.folder.name.as_str(),
                        "path": row.folder.path.as_str(),
                        "depth": row.depth,
                        "hasChildren": row.folder.has_children,
                        "expanded": self.expanded.contains(&row.folder.id),
                    })
                })
                .collect::<Vec<_>>()
        });
        serde_json::json!({"searchInput":self.search.read(cx).value(),"history":self.prefs.search_history,"historyOpen":self.history_menu.open,"historySelected":self.history_menu.selected,"historyMatches":self.history_matches(cx),"dragBusy":self.drag_busy,"gestureArmed":self.drag_candidate.is_some(),"tagEditorId":self.tag_editor_id,"tagDraft":self.tag_edit_draft,"tagInput":self.tag_input.read(cx).value(),"tagSaving":self.tag_edit_saving,"tagEditError":self.tag_edit_error,"folderRows":folder_rows,"selectedDirectory":self.selected_directory,"roots":self.roots,"scope":self.scope,"directoryRemovalPending":self.directory_removal_pending,"directoryRemovalStatus":self.directory_removal_status})
    }
    #[cfg(feature = "diagnostics")]
    pub fn diagnostic_action(&mut self, action: &str, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            "directory_root" => {
                if let Some(root) = self.roots.first() {
                    self.browse(root.path.clone(), cx);
                }
            }
            "directory_expand" => {
                if let Some(root) = self.roots.first() {
                    self.expand_folder(root.clone(), cx);
                }
            }
            "directory_child" => {
                let child = self
                    .children
                    .values()
                    .flatten()
                    .find(|folder| folder.name == "女频")
                    .cloned();
                if let Some(child) = child {
                    self.browse(child.path, cx);
                }
            }
            "directory_only_child" => {
                let child = self
                    .children
                    .values()
                    .flatten()
                    .find(|folder| folder.name == "保留")
                    .cloned();
                if let Some(child) = child {
                    self.browse(child.path, cx);
                }
            }
            "directory_refresh" => self.refresh_library(cx),
            "directory_stale" => self.browse("missing-directory".into(), cx),
            "scroll" => self
                .table
                .update(cx, |table, cx| table.scroll_to_row(80, cx)),
            "folder" => {
                self.matching_query.clear();
                if let Some(root) = self.roots.first() {
                    self.browse(root.path.clone(), cx);
                }
            }
            "search" => {
                if std::env::args().any(|a| a == "--paging-ui") {
                    self.sort = "relevance".into();
                    self.descending = false;
                    self.table
                        .update(cx, |table, _| table.delegate_mut().sort_column = None);
                }
                self.diagnostic_query("水", window, cx);
            }
            "sort_name" | "sort_duration" => {
                let duration = action == "sort_duration";
                self.sort = if duration { "duration" } else { "name" }.into();
                self.descending = false;
                self.table.update(cx, |table, _| {
                    table.delegate_mut().sort_column =
                        Some((if duration { 2 } else { 0 }, ColumnSort::Ascending))
                });
                self.query_new(cx);
            }
            "deep" => self
                .table
                .update(cx, |table, cx| table.scroll_to_row(40_000, cx)),
            "deep_next" => self
                .table
                .update(cx, |table, cx| table.scroll_to_row(40_200, cx)),
            "return_top" => self
                .table
                .update(cx, |table, cx| table.scroll_to_row(0, cx)),
            "queue_next" => self.step(1, cx),
            "queue_previous" => self.step(-1, cx),
            "hover" => {
                self.audio.volume(0.);
                self.audio.looping(false);
                self.prefs.auto_next = false;
                self.prefs.loop_track = false;
                self.prefs.audition = AuditionMode::Hover;
                let id = self
                    .rows
                    .iter()
                    .take(32)
                    .filter(|r| r.file_type.eq_ignore_ascii_case("wav") && r.seconds > 10.)
                    .max_by(|a, b| a.seconds.total_cmp(&b.seconds))
                    .map(|r| r.id);
                if let Some(id) = id {
                    self.selected = Some(id);
                    self.hover_id(id, 0.6, cx);
                    self.hover_id(id, 0.7, cx);
                }
            }
            "hover_exit" => self.hydrate(Vec::new(), cx),
            "hover_return" => {
                if let Some(id) = self.selected {
                    self.hover_id(id, 0.7, cx);
                }
            }
            "playing_browse" => {
                self.matching_query.clear();
                if let Some(root) = self.roots.first() {
                    self.browse(root.path.clone(), cx);
                }
            }
            "manual" => {
                if let Some(id) = self.selected {
                    self.play_id(id, 0.25, cx);
                    self.stop_hover(id, cx);
                }
            }
            "play_first" => {
                self.audio.volume(0.);
                if let Some(id) = self.pages.get(0).map(|track| track.id) {
                    self.play_id(id, 0.25, cx);
                }
            }
            "pause" | "resume" => self.toggle_playback(cx),
            "seek" => self.audio.seek(0.8),
            "page" => {
                self.audio.stop();
                self.queue = None;
                self.playback = PlaybackStatus::default();
                self.selected = self.rows.last().map(|r| r.id);
                self.step(1, cx);
            }
            "hover_move" => {
                if let Some(id) = self.hover_target {
                    for fraction in [0.2, 0.3, 0.5, 0.6, 0.75] {
                        self.hover_id(id, fraction, cx);
                    }
                }
            }
            "gesture_click" => {
                self.prefs.audition = AuditionMode::Waveform;
                if let Some(id) = self.pages.get(0).map(|track| track.id) {
                    let position = point(px(100.), px(20.));
                    self.arm_waveform_drag(
                        id,
                        position,
                        Bounds::new(point(px(0.), px(0.)), size(px(200.), px(40.))),
                        cx,
                    );
                    self.finish_file_gesture(position, cx);
                }
            }
            "history_open" => self.diagnostic_history_preview(window, cx),
            "history_down" | "history_accept" | "history_escape" => {
                let key = match action {
                    "history_down" => "down",
                    "history_accept" => "enter",
                    _ => "escape",
                };
                self.history_keys(
                    &KeyDownEvent {
                        keystroke: Keystroke {
                            key: key.into(),
                            ..Default::default()
                        },
                        is_held: false,
                        prefer_character_input: false,
                    },
                    window,
                    cx,
                );
            }
            "history_remove" => {
                if let Some(query) = self.prefs.search_history.first().cloned() {
                    self.remove_history(&query, cx);
                }
            }
            "clear_search" => self.clear_search(window, cx),
            "history_replay" => {
                if let Some(query) = self.prefs.search_history.first().cloned() {
                    self.recall_search(query, window, cx);
                }
            }
            "clear" => {
                self.audio.stop();
                self.scope.clear();
                self.query.clear();
                self.matching_query.clear();
                self.query_new(cx);
            }
            _ => {}
        }
        cx.notify();
    }
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let prefs = Preferences::load();
        let search = cx
            .new(|cx| InputState::new(window, cx).placeholder("搜索文件名，多个关键词用空格分隔"));
        let tag_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("输入标签，使用逗号分隔"));
        let waves = Arc::new(Mutex::new(WaveStore::default()));
        let audio = AudioEngine::new();
        audio.volume(prefs.volume);
        audio.looping(prefs.loop_track);
        let owner = cx.entity().downgrade();
        let workspace_entity = cx.entity();
        let body = cx.new(|cx| WorkspaceBody {
            owner: owner.clone(),
            _subscription: cx.observe(&workspace_entity, |_, _, cx| cx.notify()),
        });
        let table = cx.new(|cx| {
            TableState::new(
                TrackData {
                    owner,
                    pages: Arc::new(ResultPages::default()),
                    waves: waves.clone(),
                    widths: prefs.column_widths,
                    tag_editor_id: None,
                    loading: false,
                    has_more: false,
                    selected: None,
                    playback_id: None,
                    audio: audio.clone(),
                    light: prefs.light,
                    sort_column: None,
                    first_paint: None,
                },
                window,
                cx,
            )
            .col_movable(false)
        });
        let (prefs_sender, prefs_receiver) = mpsc::channel::<Preferences>();
        std::thread::spawn(move || {
            while let Ok(mut prefs) = prefs_receiver.recv() {
                while let Ok(next) = prefs_receiver.recv_timeout(Duration::from_millis(180)) {
                    prefs = next;
                }
                let _ = prefs.save();
            }
        });
        let volume_slider = cx.new(|_| SliderState::new().default_value(prefs.volume * 100.));
        let player_clock = cx.new(|_| crate::player_clock::PlayerClock::new(audio.clone()));
        let mut app = Self {
            backend: None,
            body,
            info: None,
            search: search.clone(),
            table: table.clone(),
            volume_slider: volume_slider.clone(),
            tag_input: tag_input.clone(),
            tag_editor_id: None,
            tag_edit_draft: Vec::new(),
            tag_edit_error: None,
            tag_edit_saving: false,
            player_clock,
            playing_track: None,
            roots: Vec::new(),
            children: HashMap::new(),
            expanded: HashSet::new(),
            matching: Vec::new(),
            rows: Vec::new(),
            pages: ResultPages::default(),
            viewport_range: 0..32,
            page_requests: VecDeque::new(),
            active_page: None,
            selected_index: None,
            restore_row: None,
            queue: None,
            queue_version: 0,
            queue_serial: 0,
            waves,
            prefs,
            prefs_sender,
            selected: None,
            scope: String::new(),
            selected_directory: None,
            directory_removal_pending: false,
            directory_removal_status: None,
            query: String::new(),
            first_search_page: None,
            folder_cache: None,
            matching_query: String::new(),
            matching_result_query: String::new(),
            total: 0,
            has_more: false,
            cursor: None,
            scope_version: 0,
            request_serial: 0,
            wave_serial: 0,
            wave_jobs: HashMap::new(),
            visible_ids: Vec::new(),
            decode_queue: VecDeque::new(),
            active_decodes: 0,
            busy: false,
            loading_more: false,
            sort: "relevance".into(),
            descending: false,
            favorites_only: false,
            tag_filter: "全部标签".into(),
            type_filter: None,
            tags: Vec::new(),
            errors: Vec::new(),
            warmup: MetadataWarmupProgress::default(),
            message: "正在打开素材库…".into(),
            audio,
            min_seconds: None,
            max_seconds: None,
            metadata_status: None,
            playback: PlaybackStatus::default(),
            hover_target: None,
            hover_started: false,
            hover_fraction: 0.,
            hover_epoch: 0,
            hover_seek_pending: false,
            pending_next: None,
            sidebar_resize: None,
            drag_candidate: None,
            drag_busy: false,
            history_menu: HistoryMenu::default(),
            history_scroll: ScrollHandle::new(),
            search_bounds: Arc::new(Mutex::new(Bounds::default())),
            storage_settings: None,
            last_seek: Instant::now(),
            last_ended: 0,
            focus: cx.focus_handle(),
            _subscriptions: Vec::new(),
            ready: false,
            startup_ms: 0,
            started: Instant::now(),
            aux_poll: Instant::now(),
            auto_resumed: false,
        };
        app._subscriptions.push(cx.subscribe(
            &search,
            |app, _, event: &InputEvent, cx| match event {
                InputEvent::PressEnter { .. } => app.submit(cx),
                InputEvent::Change => {
                    app.history_menu.show();
                    cx.notify();
                }
                _ => {}
            },
        ));
        let search_focus = search.focus_handle(cx);
        app._subscriptions
            .push(cx.on_focus(&search_focus, window, |app, _, cx| app.open_history(cx)));
        app._subscriptions.push(
            cx.subscribe(
                &volume_slider,
                |app, _, event: &SliderEvent, _| match event {
                    SliderEvent::Change(SliderValue::Single(value)) => {
                        app.prefs.volume = *value / 100.;
                        app.audio.volume(app.prefs.volume);
                    }
                    SliderEvent::Release(_) => app.save_preferences(),
                    _ => {}
                },
            ),
        );
        app._subscriptions.push(cx.subscribe(
            &table,
            |app, _, event: &TableEvent, cx| match event {
                TableEvent::SelectRow(index) => {
                    if let Some(track) = app.pages.get(*index) {
                        app.selected = Some(track.id);
                        app.selected_index = Some(*index);
                        app.refresh_table(cx);
                        cx.notify();
                    }
                }
                TableEvent::DoubleClickedRow(index) => {
                    if let Some(track) = app.pages.get(*index) {
                        app.play_id(track.id, 0., cx);
                    }
                }
                TableEvent::ColumnWidthsChanged(widths) => {
                    if widths.len() >= 4 {
                        app.prefs.column_widths = [
                            f32::from(widths[0]),
                            f32::from(widths[1]),
                            f32::from(widths[2]),
                            f32::from(widths[3]).max(140.),
                        ];
                        app.save_preferences();
                    }
                }
                _ => {}
            },
        ));
        app.run(
            cx,
            || {
                let backend = NativeLibrary::open_default()?;
                let info = backend.info()?;
                let roots = backend.folders(None)?;
                let children = HashMap::new();
                Ok((
                    backend,
                    info,
                    roots,
                    children,
                    sound_library_core::storage::get_storage_settings()?,
                ))
            },
            |app, (backend, info, roots, children, settings), cx| {
                app.storage_settings = Some(settings);
                app.backend = Some(backend);
                app.info = Some(info);
                app.expanded.clear();
                app.roots = roots;
                app.folder_cache = None;
                app.children = children;
                app.ready = true;
                crate::metrics::since_start("library_ready");
                app.startup_ms = app.started.elapsed().as_millis();
                app.message = "素材库就绪".into();
                app.refresh_aux(cx);
                cx.notify();
            },
        );
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                if weak.update(cx, |app, cx| app.tick(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        app
    }

    fn run<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        job: impl FnOnce() -> Result<T, String> + Send + 'static,
        apply: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        let task = cx.background_executor().spawn(async move { job() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |app, cx| match result {
                Ok(value) => apply(app, value, cx),
                Err(error) => {
                    if error != sound_library_core::foreground::CANCELLED {
                        app.message = error;
                        app.busy = false;
                        app.loading_more = false;
                        app.pending_next = None;
                        app.sync_table(cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
    fn save_preferences(&self) {
        let _ = self.prefs_sender.send(self.prefs.clone());
    }

    fn reveal_path(&mut self, path: String, cx: &mut Context<Self>) {
        self.stop_hover_any();
        self.message = "正在资源管理器中定位文件…".into();
        cx.notify();
        self.run(
            cx,
            move || platform::reveal(&PathBuf::from(path)),
            |app, (), cx| {
                app.message = "已在资源管理器中选中素材".into();
                cx.notify();
            },
        );
    }

    fn open_tag_editor(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(track) = self.track(id) else {
            return;
        };
        self.tag_editor_id = Some(id);
        self.tag_edit_draft = track.tags.clone();
        self.tag_edit_error = None;
        self.tag_edit_saving = false;
        self.tag_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.tag_input
            .update(cx, |input, cx| input.focus(window, cx));
        self.refresh_table(cx);
        cx.notify();
    }

    fn cancel_tag_editor(&mut self, cx: &mut Context<Self>) {
        if self.tag_edit_saving {
            return;
        }
        self.tag_editor_id = None;
        self.tag_edit_error = None;
        self.tag_edit_draft.clear();
        self.refresh_table(cx);
        cx.notify();
    }

    fn remove_tag_draft(&mut self, id: i64, index: usize, cx: &mut Context<Self>) {
        if self.tag_editor_id != Some(id) || self.tag_edit_saving {
            return;
        }
        if index < self.tag_edit_draft.len() {
            self.tag_edit_draft.remove(index);
            self.tag_edit_error = None;
            cx.notify();
        }
    }

    fn add_tag_input(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if self.tag_editor_id != Some(id) || self.tag_edit_saving {
            return;
        }
        let text = self.tag_input.read(cx).value().to_string();
        let mut seen = self
            .tag_edit_draft
            .iter()
            .map(|tag| tag.to_lowercase())
            .collect::<HashSet<_>>();
        self.tag_edit_draft.extend(
            parse_tags(&text)
                .into_iter()
                .filter(|tag| seen.insert(tag.to_lowercase())),
        );
        self.tag_edit_error = None;
        self.tag_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    fn tag_editor_keys(
        &mut self,
        id: i64,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tag_editor_id != Some(id) || self.tag_edit_saving {
            return;
        }
        match event.keystroke.key.as_str() {
            "escape" => {
                self.cancel_tag_editor(cx);
                cx.stop_propagation();
            }
            "enter" if event.keystroke.modifiers.control => {
                self.save_tag_editor(id, window, cx);
                cx.stop_propagation();
            }
            "enter" => {
                self.add_tag_input(id, window, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn save_tag_editor(&mut self, id: i64, _window: &mut Window, cx: &mut Context<Self>) {
        if self.tag_editor_id != Some(id) || self.tag_edit_saving {
            return;
        }
        let Some(backend) = self.backend.clone() else {
            self.tag_edit_error = Some("素材库尚未就绪，请稍后重试".into());
            cx.notify();
            return;
        };
        let mut tags = self.tag_edit_draft.clone();
        let pending = self.tag_input.read(cx).value().to_string();
        let mut seen = tags
            .iter()
            .map(|tag| tag.to_lowercase())
            .collect::<HashSet<_>>();
        tags.extend(
            parse_tags(&pending)
                .into_iter()
                .filter(|tag| seen.insert(tag.to_lowercase())),
        );
        self.tag_edit_draft = tags.clone();
        self.tag_edit_error = None;
        self.tag_edit_saving = true;
        self.refresh_table(cx);
        cx.notify();
        let task = cx
            .background_executor()
            .spawn(async move { backend.set_tags(id, tags.clone()).map(|()| tags) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |app, cx| {
                app.tag_edit_saving = false;
                match result {
                    Ok(tags) => {
                        app.pages.update(id, |row| row.tags = tags.clone());
                        if let Some(row) = app.playing_track.as_mut().filter(|row| row.id == id) {
                            Arc::make_mut(row).tags = tags;
                        }
                        app.tag_editor_id = None;
                        app.tag_edit_error = None;
                        app.message = "标签已保存".into();
                        app.refresh_aux(cx);
                        app.query_new(cx);
                    }
                    Err(error) => {
                        app.tag_edit_error = Some(error.clone());
                        app.message = format!("标签保存失败：{error}");
                        app.refresh_table(cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn sync_table(&mut self, cx: &mut Context<Self>) {
        crate::metrics::count("table_full_syncs");
        self.rows = self.pages.resident_rows();
        let pages = Arc::new(self.pages.clone());
        self.table
            .update(cx, |table, _| table.delegate_mut().pages = pages);
        self.refresh_table(cx);
    }
    fn refresh_table(&mut self, cx: &mut Context<Self>) {
        let selected = self.selected;
        let playback_id = self.playback.id;
        let audio = self.audio.clone();
        let tag_editor_id = self.tag_editor_id;
        let light = self.prefs.light;
        let loading = self.busy || self.loading_more;
        let more = self.has_more;
        let widths = self.prefs.column_widths;
        self.table.update(cx, |table, cx| {
            let d = table.delegate_mut();
            let layout_changed = d.widths != widths;
            d.selected = selected;
            d.playback_id = playback_id;
            d.audio = audio;
            d.tag_editor_id = tag_editor_id;
            d.light = light;
            d.loading = loading;
            d.has_more = more;
            d.widths = widths;
            if layout_changed {
                table.refresh(cx);
            }
            cx.notify();
        });
        self.player_clock.update(cx, |_, cx| cx.notify());
    }
    fn refresh_aux(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.run(
            cx,
            move || Ok((backend.tags()?, backend.errors()?, backend.warmup()?)),
            |app, (tags, errors, warmup), cx| {
                app.tags = tags;
                app.errors = errors;
                app.warmup = warmup;
                cx.notify();
            },
        );
    }
    fn request(&mut self, _more: bool) -> SearchRequest {
        self.request_serial += 1;
        SearchRequest {
            generation: Some(self.request_serial),
            after_id: None,
            page_cursor: None,
            query: self.query.clone(),
            folder: request_folder(&self.query, &self.scope, self.selected_directory.as_deref()),
            tag: if self.tag_filter == "全部标签" {
                String::new()
            } else {
                self.tag_filter.clone()
            },
            favorite_only: self.favorites_only,
            type_filter: self.type_filter.clone(),
            min_seconds: self.min_seconds,
            max_seconds: self.max_seconds,
            metadata_status: self.metadata_status.clone(),
            limit: Some(200),
            offset: Some(0),
            sort: Some(if self.descending && self.sort != "relevance" {
                format!("{}_desc", self.sort)
            } else {
                self.sort.clone()
            }),
        }
    }
    pub fn submit(&mut self, cx: &mut Context<Self>) {
        self.history_menu.close();
        self.query = self.search.read(cx).value().trim().to_string();
        self.matching_query = self.query.clone();
        self.prefs.remember(&self.query);
        self.save_preferences();
        self.query_new(cx);
    }
    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        self.search.focus_handle(cx).focus(window, cx);
        self.query.clear();
        self.matching_query.clear();
        self.query_new(cx);
        self.history_menu.show();
    }
    fn recall_search(&mut self, query: String, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |input, cx| {
            input.set_value(query, window, cx);
        });
        self.submit(cx);
    }
    pub fn query_new(&mut self, cx: &mut Context<Self>) {
        self.stop_hover_any();
        if self.matching_result_query != self.matching_query {
            self.matching.clear();
            self.matching_result_query.clear();
            self.folder_cache = None;
        }
        self.scope_version += 1;
        self.first_search_page = None;
        self.busy = true;
        self.loading_more = false;
        self.cursor = None;
        self.has_more = false;
        self.rows.clear();
        self.pages = ResultPages::default();
        self.page_requests.clear();
        self.active_page = None;
        self.viewport_range = 0..32;
        self.selected_index = None;
        self.restore_row = None;
        self.selected = None;
        self.pending_next = None;
        self.total = 0;
        self.visible_ids.clear();
        if let Some(backend) = &self.backend {
            backend.cancel_queries();
            for id in self.wave_jobs.keys() {
                backend.cancel_waveforms(*id);
            }
        }
        self.wave_jobs.clear();
        self.decode_queue.clear();
        self.waves.lock().unwrap().loading.clear();
        self.table
            .update(cx, |table, _| table.delegate_mut().first_paint = None);
        if self.scope.is_empty()
            && self.query.is_empty()
            && !self.favorites_only
            && self.tag_filter == "全部标签"
            && self.type_filter.is_none()
            && self.min_seconds.is_none()
            && self.max_seconds.is_none()
            && self.metadata_status.is_none()
        {
            self.busy = false;
            self.matching.clear();
            self.message = "等待搜索或选择文件夹".into();
            self.sync_table(cx);
            cx.notify();
            return;
        }
        self.sync_table(cx);
        self.table
            .update(cx, |table, cx| table.scroll_to_row(0, cx));
        cx.notify();
        if self.backend.is_none() {
            self.busy = false;
            return;
        }
        self.first_search_page = Some(FirstSearchPage::Pending(Instant::now()));
        self.total = -1;
        self.page_requests.push_back(0);
        self.start_page(cx);
    }
    fn start_search_details(&mut self, started: Instant, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let version = self.scope_version;
        let request = self.request(false);
        let matching = self.matching_query.clone();
        let serial = self.request_serial;
        if self.total < 0 {
            let counts = backend.clone();
            self.run(
                cx,
                move || Ok(counts.search_count(&request)),
                move |app, result, cx| {
                    if app.scope_version != version {
                        return;
                    }
                    if let Ok(total) = result {
                        app.total = total;
                        app.pages.total = Some(total.max(0) as usize);
                        app.sync_table(cx);
                        app.restore_search_scroll(cx);
                        if !app.busy {
                            app.message = format!("找到 {} 条素材", number(total));
                        }
                        crate::metrics::elapsed("search_exact_count", started);
                        cx.notify();
                    }
                },
            );
        }
        if !matching.is_empty() {
            let requested = matching.clone();
            self.run(
                cx,
                move || Ok(backend.matching_folders(&requested, serial)),
                move |app, result, cx| {
                    if app.scope_version != version {
                        return;
                    }
                    if let Ok(folders) = result {
                        app.matching = folders;
                        app.matching_result_query = matching;
                        app.folder_cache = None;
                        crate::metrics::elapsed("search_matching_folders", started);
                        cx.notify();
                    }
                },
            );
        }
    }
    fn restore_search_scroll(&mut self, cx: &mut Context<Self>) {
        if self.total >= 0 && let Some(row) = self.restore_row.take() {
            let row = row.min(self.total.saturating_sub(1).max(0) as usize);
            self.table
                .update(cx, |table, cx| table.scroll_to_row(row, cx));
        }
    }
    fn query_error(&mut self, error: String, cx: &mut Context<Self>) {
        if error == sound_library_core::foreground::CANCELLED {
            return;
        }
        self.message = error;
        self.busy = false;
        self.loading_more = false;
        self.pending_next = None;
        self.refresh_table(cx);
        cx.notify();
    }

    fn viewport(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        let count = self.pages.row_count();
        let range = range.start.min(count)..range.end.min(count);
        if range.is_empty() {
            self.hydrate(Vec::new(), cx);
            return;
        }
        self.viewport_range = range.clone();
        self.pages.touch(range.clone());
        let mut needed = ResultPages::page_starts(range.clone());
        if let Some(last) = needed.last().copied() {
            if last + PAGE_SIZE < count {
                needed.push(last + PAGE_SIZE);
            }
        }
        self.page_requests.retain(|p| needed.contains(p));
        if self
            .active_page
            .is_some_and(|(_, page)| !needed.contains(&page))
        {
            if let Some(backend) = &self.backend {
                backend.cancel_page();
            }
        }
        for page in needed {
            if !self.pages.has_page(page)
                && !self.page_requests.contains(&page)
                && !self.active_page.is_some_and(|(_, p)| p == page)
            {
                self.page_requests.push_back(page);
            }
        }
        self.hydrate(self.pages.loaded_in(range), cx);
        self.start_page(cx);
    }
    fn start_page(&mut self, cx: &mut Context<Self>) {
        if self.active_page.is_some() {
            return;
        }
        let Some(start) = self.page_requests.pop_front() else {
            return;
        };
        if self.pages.has_page(start) {
            self.start_page(cx);
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let request = self.request(false);
        let serial = self.request_serial;
        let request = self.pages.request_at(request, start);
        if request.page_cursor.is_some() {
            crate::metrics::count("cursor_page_requests");
        } else {
            crate::metrics::count("offset_page_requests");
        }
        self.active_page = Some((serial, start));
        let version = self.scope_version;
        let started = Instant::now();
        self.run(
            cx,
            move || {
                let result = backend.search_page(&request);
                crate::metrics::elapsed("result_page_sql", started);
                Ok(result)
            },
            move |app, result, cx| {
                if app.scope_version != version || app.active_page != Some((serial, start)) {
                    return;
                }
                app.active_page = None;
                match result {
                    Ok(result) => app.apply_page(start, result, cx),
                    Err(error) if error == sound_library_core::foreground::CANCELLED => {}
                    Err(error) if error == sound_library_core::paging::CURSOR_EXPIRED => {
                        app.rebase_view(cx)
                    }
                    Err(error) => {
                        app.page_requests.clear();
                        app.query_error(error, cx);
                    }
                }
                app.start_page(cx);
            },
        );
    }
    fn invalidate_waves(&mut self) {
        *self.waves.lock().unwrap() = WaveStore::default();
    }
    fn rebase_view(&mut self, cx: &mut Context<Self>) {
        self.invalidate_waves();
        let row = self.viewport_range.start;
        self.query_new(cx);
        self.restore_row = Some(row);
        self.message = "素材信息已更新，正在刷新当前结果…".into();
    }
    fn apply_page(&mut self, start: usize, result: SearchResponse, cx: &mut Context<Self>) {
        let complete_first_page = start == 0 && !result.has_more;
        if self
            .pages
            .insert(start, result, self.viewport_range.clone())
            .is_err()
        {
            self.rebase_view(cx);
            return;
        }
        self.busy = false;
        self.loading_more = false;
        self.has_more = self.pages.high_water < self.pages.row_count();
        if start == 0 && let Some(FirstSearchPage::Pending(started)) = self.first_search_page {
            crate::metrics::elapsed("search_first_page_delivery", started);
            self.first_search_page = Some(FirstSearchPage::Ready(started));
            self.table
                .update(cx, |table, _| table.delegate_mut().first_paint = Some(started));
            if complete_first_page {
                let total = self.pages.row_count();
                self.total = total as i64;
                self.pages.total = Some(total);
                crate::metrics::elapsed("search_exact_count", started);
            }
        }
        if let Some(index) = self.selected_index {
            self.selected = self.pages.get(index).map(|t| t.id);
        }
        self.message = if self.total >= 0 {
            format!("找到 {} 条素材", number(self.total))
        } else {
            format!("已加载 {} 条，正在统计…", self.pages.resident_count())
        };
        self.sync_table(cx);
        self.restore_search_scroll(cx);
        self.hydrate(self.pages.loaded_in(self.viewport_range.clone()), cx);
        if let Some((anchor, index)) = self.pending_next {
            if self.playback.id.or(self.selected) == Some(anchor) {
                if let Some(id) = self.pages.get(index).map(|r| r.id) {
                    self.pending_next = None;
                    self.play_id(id, 0., cx);
                }
            } else {
                self.pending_next = None;
            }
        }
        // Prefetch only adjacent rows, retaining a bounded window.
        self.viewport(self.viewport_range.clone(), cx);
        cx.notify();
    }
    fn load_more(&mut self, cx: &mut Context<Self>) {
        let next = self.pages.high_water / PAGE_SIZE * PAGE_SIZE;
        if next < self.pages.row_count() && !self.page_requests.contains(&next) {
            self.page_requests.push_back(next);
        }
        self.start_page(cx);
    }
    fn browse(&mut self, path: String, cx: &mut Context<Self>) {
        self.selected_directory = Some(path.clone());
        self.scope = path;
        // Keep a search-result tree visible while the selected folder scopes
        // the result list. Searches remain library-wide until a folder is
        // explicitly selected.
        if self.matching_query.is_empty() {
            self.query.clear();
            self.matching.clear();
        }
        self.query_new(cx);
    }
    fn expand_folder(&mut self, folder: LibraryFolder, cx: &mut Context<Self>) {
        self.folder_cache = None;
        if !folder.has_children {
            return;
        }
        if !self.expanded.insert(folder.id.clone()) {
            self.expanded.remove(&folder.id);
            cx.notify();
            return;
        }
        if self.children.contains_key(&folder.id) {
            cx.notify();
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let search_tree = !self.matching_query.is_empty();
        let version = self.scope_version;
        let path = folder.path.clone();
        let parent_id = folder.id;
        self.run(
            cx,
            move || Ok((parent_id, backend.folders(Some(&path)))),
            move |app, (id, result), cx| {
                if app.scope_version != version {
                    return;
                }
                let mut children = match result {
                    Ok(children) => children,
                    Err(error) => {
                        app.expanded.remove(&id);
                        app.folder_cache = None;
                        if !app.busy {
                            app.message = error;
                        }
                        cx.notify();
                        return;
                    }
                };
                if search_tree {
                    for child in &mut children {
                        child.id = format!("match:{}", child.path);
                    }
                }
                app.children.insert(id, children);
                app.folder_cache = None;
                cx.notify();
            },
        );
    }

    fn hydrate(&mut self, ids: Vec<i64>, cx: &mut Context<Self>) {
        if self.hover_target.is_some_and(|id| !ids.contains(&id)) {
            self.stop_hover_any();
        }
        if ids != self.visible_ids {
            let mut waves = self.waves.lock().unwrap();
            for id in &ids {
                if waves.records.contains_key(id) {
                    waves.lru.retain(|old| old != id);
                    waves.lru.push_back(*id);
                }
            }
        }
        self.visible_ids = ids.clone();
        let Some(backend) = self.backend.clone() else {
            return;
        };
        for (request, sources) in &self.wave_jobs {
            if !sources.iter().any(|id| self.visible_ids.contains(id)) {
                backend.cancel_waveforms(*request);
            }
        }
        let ids = {
            let mut waves = self.waves.lock().unwrap();
            waves
                .failed
                .retain(|_, time| time.elapsed() < Duration::from_secs(30));
            ids.into_iter()
                .filter(|id| {
                    !waves.failed.contains_key(id)
                        && !waves.records.contains_key(id)
                        && waves.loading.insert(*id)
                })
                .take(64)
                .collect::<Vec<_>>()
        };
        if ids.is_empty() {
            return;
        }
        self.wave_serial += 1;
        let request = self.wave_serial;
        let version = self.scope_version;
        let source = ids.clone();
        self.wave_jobs.insert(request, ids);
        self.run(
            cx,
            move || Ok(backend.waveforms(&source, true, request)),
            move |app, response, cx| {
                let ids = app.wave_jobs.remove(&request).unwrap_or_default();
                if app.scope_version != version {
                    return;
                }
                let response = match response {
                    Ok(response) => response,
                    Err(_) => {
                        let mut waves = app.waves.lock().unwrap();
                        for id in ids {
                            waves.loading.remove(&id);
                        }
                        return;
                    }
                };
                let returned = response
                    .records
                    .iter()
                    .map(|r| r.id)
                    .collect::<HashSet<_>>();
                {
                    let mut waves = app.waves.lock().unwrap();
                    for record in response.records {
                        waves.insert(record);
                    }
                    for id in ids {
                        if !returned.contains(&id) && app.visible_ids.contains(&id) {
                            app.decode_queue.push_back(id);
                        } else {
                            waves.loading.remove(&id);
                        }
                    }
                }
                app.refresh_table(cx);
                app.decode_next(cx);
            },
        );
    }
    fn decode_next(&mut self, cx: &mut Context<Self>) {
        while self.active_decodes < 4 {
            let Some(id) = self.decode_queue.pop_front() else {
                break;
            };
            if !self.visible_ids.contains(&id) {
                self.waves.lock().unwrap().loading.remove(&id);
                continue;
            }
            let Some(backend) = self.backend.clone() else {
                return;
            };
            self.active_decodes += 1;
            self.wave_serial += 1;
            let request = self.wave_serial;
            let version = self.scope_version;
            self.wave_jobs.insert(request, vec![id]);
            self.run(
                cx,
                move || Ok(backend.waveforms(&[id], false, request)),
                move |app, response, cx| {
                    app.wave_jobs.remove(&request);
                    app.active_decodes = app.active_decodes.saturating_sub(1);
                    if app.scope_version != version {
                        app.decode_next(cx);
                        return;
                    }
                    {
                        let mut waves = app.waves.lock().unwrap();
                        waves.loading.remove(&id);
                        match response {
                            Ok(response) if !response.records.is_empty() => {
                                for record in response.records {
                                    waves.insert(record);
                                }
                            }
                            _ => {
                                waves.failed.insert(id, Instant::now());
                            }
                        }
                    }
                    app.refresh_table(cx);
                    app.decode_next(cx);
                },
            );
        }
    }

    fn track(&self, id: i64) -> Option<Arc<TrackRecord>> {
        self.pages
            .track(id)
            .or_else(|| self.playing_track.as_ref().filter(|t| t.id == id).cloned())
    }
    fn play_id(&mut self, id: i64, fraction: f64, cx: &mut Context<Self>) {
        self.stop_hover_any();
        self.pending_next = None;
        let Some(track) = self.track(id) else {
            return;
        };
        if let Some(index) = self.pages.index_of(id) {
            self.queue_version += 1;
            if let Some(backend) = &self.backend {
                backend.cancel_queue();
            }
            let request = self.request(false);
            self.queue = Some(PlayQueue::new(
                request,
                self.pages.clone(),
                index,
                self.queue_version,
            ));
        }
        self.play_track(track, fraction, cx);
    }
    fn begin_play_id(&mut self, id: i64, fraction: f64, cx: &mut Context<Self>) {
        if let Some(track) = self.track(id) {
            self.play_track(track, fraction, cx);
        }
    }
    fn play_track(&mut self, track: Arc<TrackRecord>, fraction: f64, cx: &mut Context<Self>) {
        let Some(path) = &track.source_path else {
            self.message = "源文件路径不可用".into();
            cx.notify();
            return;
        };
        let id = track.id;
        let seconds = self
            .waves
            .lock()
            .unwrap()
            .records
            .get(&id)
            .map(|r| r.seconds)
            .unwrap_or(track.seconds);
        self.selected = Some(id);
        self.selected_index = self.pages.index_of(id);
        self.playing_track = Some(track.clone());
        self.audio.play(
            AudioClip {
                id,
                path: PathBuf::from(path),
                seconds,
            },
            fraction,
        );
        self.refresh_table(cx);
        cx.notify();
    }
    fn hover_id(&mut self, id: i64, fraction: f64, cx: &mut Context<Self>) {
        if self.history_menu.open
            || self.drag_candidate.is_some()
            || self.drag_busy
            || self.prefs.audition != AuditionMode::Hover
        {
            return;
        }
        self.hover_fraction = fraction;
        if self.hover_target == Some(id) && self.hover_started {
            if !self.hover_seek_pending {
                self.hover_seek_pending = true;
                let epoch = self.hover_epoch;
                let wait = Duration::from_millis(24).saturating_sub(self.last_seek.elapsed());
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(wait).await;
                    let _ = this.update(cx, |app, _| {
                        if app.hover_epoch == epoch
                            && app.hover_target == Some(id)
                            && app.hover_started
                        {
                            app.hover_seek_pending = false;
                            app.audio.seek(app.hover_fraction);
                            app.last_seek = Instant::now();
                        }
                    });
                })
                .detach();
            }
            return;
        }
        if self.hover_target == Some(id) {
            return;
        }
        self.stop_hover_any();
        self.hover_target = Some(id);
        self.hover_fraction = fraction;
        self.hover_started = true;
        self.last_seek = Instant::now();
        let submitted = Instant::now();
        self.begin_play_id(id, fraction, cx);
        crate::metrics::elapsed("hover_command_submit", submitted);
    }
    fn stop_hover(&mut self, id: i64, cx: &mut Context<Self>) {
        if self.hover_target == Some(id) {
            self.stop_hover_any();
            cx.notify();
        }
    }
    fn stop_hover_any(&mut self) {
        if self.hover_started {
            self.audio.stop();
        }
        self.hover_target = None;
        self.hover_started = false;
        self.hover_epoch += 1;
        self.hover_seek_pending = false;
    }
    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        if !self.hover_started && self.playback.id.is_some() && self.queue.is_some() {
            let Some(queue) = &self.queue else {
                return;
            };
            if queue.invalidated {
                self.message = "播放队列已更新，请重新选择素材播放".into();
                cx.notify();
                return;
            }
            let target = (queue.current as isize + delta).max(0) as usize;
            if target >= queue.pages.row_count() {
                return;
            }
            self.queue_step(target, cx);
            return;
        }
        let current = self.playback.id.or(self.selected);
        let index = current.and_then(|id| self.pages.index_of(id));
        let target = index
            .map(|i| (i as isize + delta).max(0) as usize)
            .unwrap_or(0);
        if let Some(id) = self.pages.get(target).map(|r| r.id) {
            self.play_id(id, 0., cx);
        } else if target < self.pages.row_count() {
            if let Some(anchor) = current {
                self.pending_next = Some((anchor, target));
                let page = target / PAGE_SIZE * PAGE_SIZE;
                if !self.page_requests.contains(&page) {
                    self.page_requests.push_front(page);
                }
                self.start_page(cx);
            }
        }
    }
    fn queue_step(&mut self, target: usize, cx: &mut Context<Self>) {
        let Some(queue) = &mut self.queue else {
            return;
        };
        if let Some(track) = queue.pages.get(target).cloned() {
            queue.current = target;
            queue.pending = None;
            queue.pages.touch(target..target + 1);
            self.stop_hover_any();
            self.play_track(track, 0., cx);
            return;
        }
        queue.pending = Some(target);
        if queue.loading.is_some() {
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let page = target / PAGE_SIZE * PAGE_SIZE;
        self.queue_serial += 1;
        let serial = self.queue_serial;
        let mut request = queue.pages.request_at(queue.request.clone(), page);
        request.generation = Some(serial);
        queue.loading = Some((serial, page));
        let version = queue.version;
        self.message = "正在准备播放队列的下一页…".into();
        cx.notify();
        self.run(
            cx,
            move || Ok(backend.queue_page(&request)),
            move |app, result, cx| {
                let Some(queue) = &mut app.queue else {
                    return;
                };
                if queue.version != version || queue.loading != Some((serial, page)) {
                    return;
                }
                queue.loading = None;
                let result = result.and_then(|result| {
                    queue
                        .pages
                        .insert(page, result, queue.current..queue.current + 1)
                });
                match result {
                    Ok(()) => {
                        if let Some(target) = queue.pending.take() {
                            app.queue_step(target, cx);
                        }
                    }
                    Err(error) if error == sound_library_core::foreground::CANCELLED => {}
                    Err(error) => {
                        queue.pending = None;
                        queue.invalidated = true;
                        app.message = format!("无法继续播放队列：{error}");
                        cx.notify();
                    }
                }
            },
        );
    }
    fn tick(&mut self, cx: &mut Context<Self>) {
        if self.ready
            && !self.auto_resumed
            && self.started.elapsed() > Duration::from_secs(2)
            && std::env::var_os("SOUND_LIBRARY_NATIVE_SNAPSHOT").is_none()
        {
            self.auto_resumed = true;
            if let Some(backend) = self.backend.clone() {
                self.run(
                    cx,
                    move || backend.resume_waveforms_if_enabled(),
                    |_, _, _| {},
                );
            }
        }
        if self.ready && self.aux_poll.elapsed() > Duration::from_millis(1500) {
            self.aux_poll = Instant::now();
            if let Some(backend) = &self.backend {
                if let Ok(progress) = backend.warmup() {
                    let done = matches!(
                        progress.status.as_str(),
                        "completed" | "failed" | "cancelled"
                    ) && matches!(self.warmup.status.as_str(), "running" | "starting");
                    let changed = self.warmup.status != progress.status
                        || self.warmup.ready != progress.ready
                        || self.warmup.errors != progress.errors
                        || self.warmup.total != progress.total;
                    self.warmup = progress;
                    if done {
                        self.refresh_aux(cx);
                    }
                    if changed {
                        cx.notify();
                    }
                }
            }
        }
        let status = self.audio.status();
        let changed = status.id != self.playback.id
            || status.playing != self.playback.playing
            || status.loading != self.playback.loading
            || status.error != self.playback.error
            || status.ended != self.playback.ended;
        self.player_clock
            .update(cx, |clock, cx| clock.update_status(status.clone(), cx));
        self.playback = status;
        if let Some(error) = &self.playback.error {
            self.message = error.clone();
        }
        if self.playback.ended && self.playback.generation != self.last_ended {
            self.last_ended = self.playback.generation;
            if self.prefs.auto_next && !self.prefs.loop_track && !self.hover_started {
                self.step(1, cx);
            }
        }
        if changed {
            self.refresh_table(cx);
            cx.notify();
        }
    }
    fn arm_drag(&mut self, id: i64, position: Point<Pixels>, cx: &mut Context<Self>) {
        self.arm_file_gesture(id, position, None, cx);
    }
    fn arm_file_gesture(
        &mut self,
        id: i64,
        position: Point<Pixels>,
        waveform: Option<Bounds<Pixels>>,
        cx: &mut Context<Self>,
    ) {
        if self.drag_busy {
            return;
        }
        if !self.track(id).is_some_and(|t| t.source_path.is_some()) {
            self.message = "源文件路径不可用".into();
            cx.notify();
            return;
        }
        if waveform.is_none() {
            self.stop_hover_any();
        }
        self.selected = Some(id);
        self.selected_index = self.pages.index_of(id);
        self.drag_candidate = Some(FileGesture {
            id,
            start: position,
            waveform,
        });
        self.refresh_table(cx);
        cx.notify();
    }
    fn move_drag(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(gesture) = self.drag_candidate else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.drag_candidate = None;
            return;
        }
        if gesture.crossed_threshold(event.position) {
            self.drag_candidate = None;
            self.drag_id(gesture.id, window, cx);
        }
    }
    fn arm_waveform_drag(
        &mut self,
        id: i64,
        position: Point<Pixels>,
        bounds: Bounds<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.arm_file_gesture(id, position, Some(bounds), cx);
    }
    fn finish_file_gesture(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if let Some(gesture) = self.drag_candidate.take() {
            if self.prefs.audition == AuditionMode::Waveform {
                if let Some(fraction) = gesture.click_fraction(position) {
                    self.play_id(gesture.id, fraction, cx);
                }
            }
        }
    }
    fn drag_id(&mut self, id: i64, _window: &mut Window, cx: &mut Context<Self>) {
        if self.drag_busy {
            return;
        }
        self.stop_hover_any();
        let Some(track) = self.track(id) else {
            return;
        };
        let Some(path) = track.source_path.clone() else {
            self.message = "源文件路径不可用".into();
            cx.notify();
            return;
        };
        let roots = self
            .roots
            .iter()
            .filter_map(|root| root.source_path.as_deref().map(PathBuf::from))
            .collect::<Vec<_>>();
        let session = crate::native_drag::start(
            PathBuf::from(path),
            roots,
            cx.foreground_executor(),
            cx.background_executor(),
        );
        self.drag_busy = true;
        self.message = format!("拖出原始文件：{}", track.name);
        cx.notify();
        cx.spawn(async move |this, cx| {
            loop {
                match session.receiver.try_recv() {
                    Ok(result) => {
                        let _ = this.update(cx, |app, cx| {
                            app.drag_busy = false;
                            app.message = match result {
                                Ok(crate::native_drag::DragOutcome::Accepted) => {
                                    "原始文件已交给目标软件".into()
                                }
                                Ok(crate::native_drag::DragOutcome::Cancelled) => {
                                    "已取消拖拽".into()
                                }
                                Err(error) => error,
                            };
                            cx.notify();
                        });
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        if this.update(cx, |_, _| {}).is_err() {
                            break;
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(25))
                            .await;
                    }
                    Err(_) => {
                        let _ = this.update(cx, |app, cx| {
                            app.drag_busy = false;
                            app.message = "文件拖拽已结束".into();
                            cx.notify();
                        });
                        break;
                    }
                }
            }
        })
        .detach();
    }
}

fn number(value: i64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out.chars().rev().collect()
}

impl Workspace {
    fn folder_rows(&mut self) -> Vec<FolderRow> {
        if let Some(rows) = &self.folder_cache {
            return rows.clone();
        }
        crate::metrics::count("folder_tree_builds");
        fn append(
            app: &Workspace,
            nodes: &[LibraryFolder],
            depth: usize,
            out: &mut Vec<FolderRow>,
        ) {
            for node in nodes {
                out.push(FolderRow {
                    folder: node.clone(),
                    depth,
                });
                if app.expanded.contains(&node.id) {
                    if let Some(children) = app.children.get(&node.id) {
                        append(app, children, depth + 1, out);
                    }
                }
            }
        }
        let mut rows = Vec::new();
        if self.matching_query.is_empty() {
            append(self, &self.roots, 0, &mut rows);
            self.folder_cache = Some(rows.clone());
            return rows;
        }
        self.expanded
            .extend(search_ancestor_expansion_ids(&self.matching, &self.roots));
        let mut nodes = std::collections::BTreeMap::<String, LibraryFolder>::new();
        for matched in self.matching.clone() {
            let mut path = matched.path.clone();
            let mut direct = true;
            loop {
                if path.is_empty() {
                    break;
                }
                let name = path.rsplit('/').next().unwrap_or(&path).to_string();
                nodes.entry(path.clone()).or_insert_with(|| {
                    if direct {
                        matched.clone()
                    } else {
                        LibraryFolder {
                            id: format!("match:{path}"),
                            name,
                            path: path.clone(),
                            source_path: None,
                            count: 0,
                            has_children: true,
                            is_root: false,
                            available: true,
                        }
                    }
                });
                if self.roots.iter().any(|r| {
                    sound_library_core::path_identity::canonical_compare_key(std::path::Path::new(
                        &r.path,
                    )) == sound_library_core::path_identity::canonical_compare_key(
                        std::path::Path::new(&path),
                    )
                }) {
                    break;
                }
                let Some((parent, _)) = path.rsplit_once('/') else {
                    break;
                };
                path = parent.to_string();
                direct = false;
                if path.ends_with(':') || path == "//?" {
                    break;
                }
            }
        }
        let mut children = std::collections::BTreeMap::<Option<String>, Vec<String>>::new();
        for path in nodes.keys() {
            let parent = if path.is_empty() {
                None
            } else if let Some((parent, _)) = path.rsplit_once('/') {
                nodes.contains_key(parent).then(|| parent.to_string())
            } else if nodes.contains_key("") {
                Some(String::new())
            } else {
                None
            };
            children.entry(parent).or_default().push(path.clone());
        }
        for paths in children.values_mut() {
            paths.sort_by_key(|path| {
                nodes
                    .get(path)
                    .map(|folder| folder.name.to_lowercase())
                    .unwrap_or_default()
            });
        }
        fn append_matches(
            app: &Workspace,
            folder: LibraryFolder,
            depth: usize,
            nodes: &std::collections::BTreeMap<String, LibraryFolder>,
            children: &std::collections::BTreeMap<Option<String>, Vec<String>>,
            out: &mut Vec<FolderRow>,
        ) {
            let path = folder.path.clone();
            let id = format!("match:{path}");
            let mut folder = folder;
            folder.id = id.clone();
            out.push(FolderRow {
                folder: folder.clone(),
                depth,
            });
            if !app.expanded.contains(&id) {
                return;
            }

            let nested_folders = if let Some(loaded) = app.children.get(&id) {
                loaded.clone()
            } else {
                children
                    .get(&Some(path.clone()))
                    .into_iter()
                    .flatten()
                    .filter_map(|child_path| nodes.get(child_path).cloned())
                    .collect()
            };
            let mut seen = HashSet::new();
            for child in nested_folders {
                if !seen.insert(child.path.clone()) {
                    continue;
                }
                let child = nodes.get(&child.path).cloned().unwrap_or(child);
                append_matches(app, child, depth + 1, nodes, children, out);
            }
        }
        if let Some(top_level) = children.get(&None) {
            for path in top_level {
                if let Some(folder) = nodes.get(path) {
                    append_matches(self, folder.clone(), 0, &nodes, &children, &mut rows);
                }
            }
        }
        self.folder_cache = Some(rows.clone());
        rows
    }
    fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prefs.light = !self.prefs.light;
        Theme::change(
            if self.prefs.light {
                ThemeMode::Light
            } else {
                ThemeMode::Dark
            },
            Some(window),
            cx,
        );
        crate::set_palette(self.prefs.light, cx);
        self.save_preferences();
        self.refresh_table(cx);
        cx.notify();
    }
    fn toggle_playback(&mut self, cx: &mut Context<Self>) {
        self.pending_next = None;
        if self.playback.ended {
            if let Some(id) = self.playback.id {
                self.play_id(id, 0., cx);
            }
            return;
        }
        if self.hover_started {
            let id = self.hover_target;
            let fraction = if self.playback.seconds > 0.0 {
                self.playback.position / self.playback.seconds
            } else {
                0.0
            };
            self.stop_hover_any();
            if let Some(id) = id {
                self.play_id(id, fraction, cx);
            }
            return;
        }
        self.stop_hover_any();
        if self.playback.id.is_some() {
            self.audio.toggle();
        } else if let Some(id) = self.selected {
            self.play_id(id, 0., cx);
        }
        cx.notify();
    }
    fn toggle_favorite(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selected.or(self.playback.id) else {
            return;
        };
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.run(
            cx,
            move || backend.favorite(id),
            move |app, value, cx| {
                app.pages.update(id, |row| row.favorite = value);
                if let Some(row) = app.playing_track.as_mut().filter(|row| row.id == id) {
                    Arc::make_mut(row).favorite = value;
                }
                app.sync_table(cx);
                cx.notify();
            },
        );
    }
    fn choose_folders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("添加素材文件夹".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                let _ = cx.update(|window, cx| {
                    let _ = this.update(cx, |app, cx| app.confirm_import(paths, window, cx));
                });
            }
        })
        .detach();
    }
    fn confirm_import(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let owner = cx.entity().downgrade();
        let names = paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let settings = sound_library_core::storage::waveform_preferences().unwrap_or((2, true));
        let auto = settings.1;
        let text = format!(
            "{names}\n\n自动波形缓存：{} · 并发 {}\n可在设置中调整缓存选项。",
            if auto { "开启" } else { "关闭" },
            settings.0
        );
        window.open_dialog(cx, move |dialog, _, _| {
            let paths = paths.clone();
            let owner = owner.clone();
            dialog
                .title("添加素材文件夹")
                .width(px(650.))
                .child(div().text_size(px(14.)).child(text.clone()))
                .button_props(
                    gpui_kit::component::dialog::DialogButtonProps::default()
                        .ok_text("开始导入")
                        .cancel_text("取消"),
                )
                .on_ok(move |_, _, cx| {
                    let _ = owner.update(cx, |app, cx| {
                        let Some(backend) = app.backend.clone() else {
                            return;
                        };
                        app.busy = true;
                        app.message = "正在扫描素材文件…".into();
                        let paths = paths.clone();
                        app.run(
                            cx,
                            move || {
                                let report = backend.import(paths, auto)?;
                                Ok((report, backend.info()?, backend.folders(None)?))
                            },
                            |app, (report, info, roots), cx| {
                                app.info = Some(info);
                                app.roots = roots;
                                app.folder_cache = None;
                                app.children.clear();
                                app.folder_cache = None;
                                app.expanded.clear();
                                app.busy = false;
                                app.message =
                                    format!("导入完成 · 新增 {} 条", number(report.added as i64));
                                app.invalidate_waves();
                                app.query_new(cx);
                            },
                        );
                        cx.notify();
                    });
                    true
                })
        });
    }
    fn refresh_library(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.busy = true;
        self.message = "正在刷新素材库…".into();
        self.run(
            cx,
            move || {
                backend.refresh()?;
                Ok((backend.info()?, backend.folders(None)?))
            },
            |app, (info, roots), cx| {
                app.info = Some(info);
                app.roots = roots;
                app.folder_cache = None;
                app.children.clear();
                app.folder_cache = None;
                app.expanded.clear();
                app.busy = false;
                app.invalidate_waves();
                app.query_new(cx);
            },
        );
    }
    fn open_history(&mut self, cx: &mut Context<Self>) {
        self.stop_hover_any();
        self.history_menu.show();
        cx.notify();
    }
    fn history_matches(&self, cx: &App) -> Vec<String> {
        search_history::matches(&self.prefs.search_history, &self.search.read(cx).value())
    }
    fn remove_history(&mut self, query: &str, cx: &mut Context<Self>) {
        self.prefs.search_history.retain(|item| item != query);
        self.save_preferences();
        self.history_menu.show();
        cx.notify();
    }
    fn history_keys(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if key == "tab" {
            self.history_menu.close();
            cx.notify();
            return;
        }
        if event.keystroke.modifiers.modified() {
            return;
        }
        let matches = self.history_matches(cx);
        match key {
            "down" | "up" => {
                self.history_menu
                    .navigate(matches.len(), if key == "down" { 1 } else { -1 });
                if let Some(index) = self.history_menu.selected {
                    self.history_scroll.scroll_to_item(index);
                }
                cx.notify();
                cx.stop_propagation();
            }
            "escape" if self.history_menu.open => {
                self.history_menu.close();
                cx.notify();
                cx.stop_propagation();
            }
            "enter" if self.history_menu.open && self.history_menu.selected.is_some() => {
                if let Some(query) = self
                    .history_menu
                    .selected
                    .and_then(|index| matches.get(index))
                    .cloned()
                {
                    self.recall_search(query, window, cx);
                    cx.stop_propagation();
                }
            }
            _ => {}
        }
    }

    fn navigation_keys(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.modifiers.modified()
            || self.history_menu.open
            || self.tag_editor_id.is_some()
            || self.drag_candidate.is_some()
            || self.drag_busy
            || self.search.focus_handle(cx).is_focused(window)
        {
            return;
        }
        let delta = match event.keystroke.key.as_str() {
            "up" => -1,
            "down" => 1,
            _ => return,
        };
        self.step(delta, cx);
        cx.stop_propagation();
    }
    fn render_search_box(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let matches = self.history_matches(cx);
        let mut list = div()
            .id("search-history-list")
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .max_h(px(280.))
            .overflow_y_scroll()
            .track_scroll(&self.history_scroll);
        if matches.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .py_4()
                    .text_size(px(13.))
                    .text_color(cx.theme().muted_foreground)
                    .child(if self.prefs.search_history.is_empty() {
                        "搜索后会在这里保存最近记录"
                    } else {
                        "没有匹配的历史记录"
                    }),
            );
        }
        for (index, query) in matches.iter().enumerate() {
            let recall = query.clone();
            let remove = query.clone();
            list = list.child(
                div()
                    .id(("search-history-row", index))
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded_md()
                    .child(
                        Button::new(("search-history-item", index))
                            .ghost()
                            .small()
                            .h(px(38.))
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .text_size(px(14.))
                                    .child(Icon::new(IconName::Clock).size_4())
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_ellipsis()
                                            .child(query.clone()),
                                    ),
                            )
                            .accessibility_label(format!("搜索历史：{query}"))
                            .selected(self.history_menu.selected == Some(index))
                            .flex_1()
                            .min_w_0()
                            .justify_start()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|app, _, window, cx| {
                                    app.search.focus_handle(cx).focus(window, cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .on_click(cx.listener(move |app, _, window, cx| {
                                app.recall_search(recall.clone(), window, cx)
                            })),
                    )
                    .child(
                        Button::new(("search-history-remove", index))
                            .ghost()
                            .small()
                            .icon(IconName::X)
                            .accessibility_label(format!("移除搜索记录：{query}"))
                            .tooltip("移除此条记录")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|app, _, window, cx| {
                                    app.search.focus_handle(cx).focus(window, cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .on_click(
                                cx.listener(move |app, _, _, cx| app.remove_history(&remove, cx)),
                            ),
                    ),
            );
        }
        let popup = div()
            .id("search-history-popup")
            .absolute()
            .top(px(50.))
            .left_0()
            .w_full()
            .max_w(px(560.))
            .occlude()
            .bg(cx.theme().tokens.popover)
            .border_1()
            .border_color(cx.theme().border)
            .rounded_lg()
            .shadow_lg()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("最近搜索")
                    .child(
                        div()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("{} 条", matches.len())),
                    ),
            )
            .child(list)
            .child(
                div()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .text_size(px(11.))
                    .text_color(cx.theme().muted_foreground)
                    .child("↑↓ 选择   Enter 搜索   Esc 收起"),
            )
            .on_mouse_down_out(cx.listener(|app, event: &MouseDownEvent, _, cx| {
                if !app.search_bounds.lock().unwrap().contains(&event.position) {
                    app.history_menu.close();
                    cx.notify();
                }
            }));
        let bounds = self.search_bounds.clone();
        div()
            .id("search-field")
            .relative()
            .flex_1()
            .min_w_0()
            .h(px(44.))
            .capture_key_down(cx.listener(Self::history_keys))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|app, _, _, cx| app.open_history(cx)),
            )
            .child(
                Input::new(&self.search)
                    .with_size(gpui_kit::component::Size::Large)
                    .h(px(44.))
                    .rounded_lg()
                    .bg(ui::palette(self.prefs.light).panel)
                    .w_full()
                    .prefix(Icon::new(IconName::Search).size_4())
                    .suffix(
                        Button::new("search-clear")
                            .ghost()
                            .small()
                            .icon(IconName::X)
                            .accessibility_label("清空搜索")
                            .tooltip("清空搜索词，保留搜索历史")
                            .disabled(
                                self.search.read(cx).value().is_empty() && self.query.is_empty(),
                            )
                            .on_click(
                                cx.listener(|app, _, window, cx| app.clear_search(window, cx)),
                            ),
                    ),
            )
            .child(
                canvas(
                    move |rect, _, _| {
                        *bounds.lock().unwrap() = rect;
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .when(self.history_menu.open, |this| {
                this.child(deferred(popup).with_priority(20))
            })
            .into_any_element()
    }

    fn edit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(track) = self
            .selected
            .or(self.playback.id)
            .and_then(|id| self.track(id))
        else {
            return;
        };
        let id = track.id;
        let note = cx.new(|cx| TextareaState::new(window, cx).placeholder("备注"));
        note.update(cx, |input, cx| {
            input.set_value(track.note.clone(), window, cx)
        });
        let tags = cx.new(|cx| InputState::new(window, cx).placeholder("标签，以逗号分隔"));
        tags.update(cx, |input, cx| {
            input.set_value(track.tags.join(", "), window, cx)
        });
        let owner = cx.entity().downgrade();
        let title = track.name.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let note = note.clone();
            let tags = tags.clone();
            let owner = owner.clone();
            dialog
                .title(title.clone())
                .width(px(640.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child("备注")
                        .child(Textarea::new(&note).h(px(140.)))
                        .child("标签")
                        .child(Input::new(&tags)),
                )
                .button_props(
                    gpui_kit::component::dialog::DialogButtonProps::default()
                        .ok_text("保存")
                        .cancel_text("取消"),
                )
                .on_ok(move |_, _, cx| {
                    let note = note.read(cx).value().to_string();
                    let tags = tags
                        .read(cx)
                        .value()
                        .split([',', '，'])
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect::<Vec<_>>();
                    let _ = owner.update(cx, |app, cx| {
                        if let Some(backend) = app.backend.clone() {
                            app.run(
                                cx,
                                move || {
                                    backend.note(id, note.clone())?;
                                    backend.set_tags(id, tags.clone())?;
                                    Ok((note, tags))
                                },
                                move |app, (note, tags), cx| {
                                    app.pages.update(id, |row| {
                                        row.note = note.clone();
                                        row.tags = tags.clone();
                                    });
                                    if let Some(row) =
                                        app.playing_track.as_mut().filter(|row| row.id == id)
                                    {
                                        let row = Arc::make_mut(row);
                                        row.note = note;
                                        row.tags = tags;
                                    }
                                    app.message = "素材信息已保存".into();
                                    app.sync_table(cx);
                                    app.refresh_aux(cx);
                                },
                            );
                        }
                    });
                    true
                })
        });
    }
    fn errors_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let errors = self.errors.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let content = div()
                .id("index-errors-list")
                .flex()
                .flex_col()
                .gap_3()
                .max_h(px(520.))
                .overflow_y_scroll()
                .children(errors.iter().map(|error| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_3()
                        .border_b_1()
                        .child(div().text_size(px(14.)).child(
                            sound_library_core::path_identity::strip_extended_prefix_text(
                                &error.path,
                            ),
                        ))
                        .child(
                            div()
                                .text_size(px(12.))
                                .opacity(0.7)
                                .child(error.message.clone()),
                        )
                }));
            dialog
                .title(format!("索引读取问题 · {} 条", errors.len()))
                .width(px(830.))
                .child(content)
        });
    }
    fn settings_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let owner = cx.entity().downgrade();
        let preferences = self.prefs.clone();
        let warmup = self.warmup.clone();
        let settings = self.storage_settings.clone();
        window.open_dialog(cx,move|dialog,_,cx|{
            let live=owner.upgrade();
            let preferences=live.as_ref().map(|app|app.read(cx).prefs.clone()).unwrap_or_else(||preferences.clone());
            let warmup=live.as_ref().map(|app|app.read(cx).warmup.clone()).unwrap_or_else(||warmup.clone());
            let settings=live.as_ref().and_then(|app|app.read(cx).storage_settings.clone()).or_else(||settings.clone());
            let mode_owner=owner.clone();let next_owner=owner.clone();let cache_owner=owner.clone();let data_owner=owner.clone();let import_owner=owner.clone();let tags_owner=owner.clone();let more_owner=owner.clone();let less_owner=owner.clone();
            let workers=settings.as_ref().map(|s|s.waveform_workers).unwrap_or(2);let maximum=settings.as_ref().map(|s|s.max_waveform_workers).unwrap_or(32);
            dialog.title("设置").width(px(650.)).child(div().flex().flex_col().gap_5()
                .child(div().flex().flex_col().gap_2().child("播放与试听")
                    .child(Button::new("settings-mode").label(format!("试听方式：{}",preferences.audition.label())).on_click(move|_,window,cx|{let _=mode_owner.update(cx,|app,cx|{app.stop_hover_any();app.prefs.audition=app.prefs.audition.next();app.save_preferences();cx.notify();});window.close_dialog(cx);let _=mode_owner.update(cx,|app,cx|app.settings_dialog(window,cx));}))
                    .child(Button::new("settings-next").label(format!("播完自动下一条：{}",if preferences.auto_next{"开"}else{"关"})).on_click(move|_,_,cx|{let _=next_owner.update(cx,|app,cx|{app.prefs.auto_next=!app.prefs.auto_next;app.save_preferences();cx.notify();});})))
                .child(div().flex().flex_col().gap_2().child("波形缓存")
                    .child(format!("已缓存 {} / {} · {} 条读取失败",number(warmup.ready as i64),number(warmup.total as i64),warmup.errors))
                    .child(div().flex().gap_2().items_center().child(Button::new("workers-less").label("−").on_click(move|_,_,cx|{let _=less_owner.update(cx,|app,cx|app.adjust_workers(-1,cx));})).child(format!("{workers} 并发 / 最多 {maximum}"))
                        .child(Button::new("workers-more").label("＋").on_click(move|_,_,cx|{let _=more_owner.update(cx,|app,cx|app.adjust_workers(1,cx));})))
                    .child(Button::new("settings-auto-cache").label(format!("导入自动生成波形：{}",if settings.as_ref().is_some_and(|s|s.auto_cache_on_import){"开"}else{"关"})).on_click(move|_,window,cx|{window.close_dialog(cx);let _=import_owner.update(cx,|app,cx|{app.run(cx,move||{let (workers,auto)=sound_library_core::storage::waveform_preferences()?;sound_library_core::storage::set_waveform_preferences(workers,!auto)},|app,settings,cx|{app.message=format!("导入自动波形缓存：{}",if settings.auto_cache_on_import{"开"}else{"关"});cx.notify();});});}))
                    .child(Button::new("settings-cache").label(if matches!(warmup.status.as_str(),"running"|"starting"){"暂停预生成"}else{"继续预生成"}).on_click(move|_,_,cx|{let _=cache_owner.update(cx,|app,cx|app.toggle_cache(cx));})))
                .child(div().flex().flex_col().gap_2().child("数据与缓存位置").child(div().text_size(px(13.)).opacity(0.7).child(settings.as_ref().map(|s|s.data_directory.clone()).unwrap_or_default())).child(Button::new("move-data").label("更改数据目录").on_click(move|_,window,cx|{window.close_dialog(cx);let _=data_owner.update(cx,|app,cx|app.choose_data_directory(window,cx));})))
                .child(Button::new("manage-tags").ghost().label("标签管理").on_click(move|_,window,cx|{window.close_dialog(cx);let _=tags_owner.update(cx,|app,cx|app.tag_management(window,cx));})))
        });
    }
    fn adjust_workers(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.run(
            cx,
            move || {
                let (workers, auto) = sound_library_core::storage::waveform_preferences()?;
                let max = sound_library_core::storage::max_waveform_workers();
                let workers = (workers as isize + delta).clamp(1, max as isize) as usize;
                sound_library_core::storage::set_waveform_preferences(workers, auto)
            },
            |app, settings, cx| {
                app.message = format!("缓存并发已改为 {}", settings.waveform_workers);
                app.storage_settings = Some(settings);
                cx.notify();
            },
        );
    }
    fn toggle_cache(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let pause = matches!(self.warmup.status.as_str(), "running" | "starting");
        self.run(
            cx,
            move || {
                if pause {
                    backend.pause_waveforms()
                } else {
                    backend.start_waveforms()
                }
            },
            |app, progress, cx| {
                app.warmup = progress;
                cx.notify();
            },
        );
    }
}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Drop for Workspace {
    fn drop(&mut self) {
        self.audio.shutdown();
    }
}
impl Workspace {
    fn render_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        crate::metrics::count("workspace_body_renders");
        let palette = ui::palette(self.prefs.light);
        let background = palette.canvas;
        let sidebar = palette.sidebar;
        let surface = palette.panel;
        let compact = f32::from(window.viewport_size().width) - self.prefs.sidebar_width < 800.;
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let scope_label = if self.scope.is_empty() || self.scope == "all" {
            "全部素材".to_string()
        } else {
            self.scope
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(&self.scope)
                .to_string()
        };
        let folder_rows = self.folder_rows();
        let weak = cx.entity().downgrade();
        let tree = uniform_list(
            "folder-tree",
            folder_rows.len(),
            cx.processor(move |this, range: Range<usize>, _, _| {
                range
                    .map(|index| {
                        let row = folder_rows[index].clone();
                        let folder = row.folder;
                        let id = folder.id.clone();
                        let expanded = this.expanded.contains(&id);
                        let active = this.scope == folder.path;
                        let expand_owner = weak.clone();
                        let browse_owner = weak.clone();
                        let expand_folder = folder.clone();
                        let path = folder.path.clone();
                        div()
                            .id(("folder", index))
                            .h(px(38.))
                            .w_full()
                            .flex()
                            .items_center()
                            .gap_2()
                            .pl(px(10. + row.depth as f32 * 16.))
                            .pr_2()
                            .rounded_sm()
                            .when(active, |div| {
                                div.bg(ui::palette(this.prefs.light).accent_wash)
                                    .border_l_2()
                                    .border_color(ui::palette(this.prefs.light).accent)
                            })
                            .hover(|style| style.bg(ui::palette(this.prefs.light).raised))
                            .child(
                                Button::new(("folder-chevron", index))
                                    .ghost()
                                    .small()
                                    .icon(if expanded {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .disabled(!folder.has_children)
                                    .on_click(move |_, _, cx| {
                                        let _ = expand_owner.update(cx, |app, cx| {
                                            app.expand_folder(expand_folder.clone(), cx)
                                        });
                                        cx.stop_propagation();
                                    }),
                            )
                            .child(
                                Icon::new(if expanded {
                                    IconName::FolderOpen
                                } else {
                                    IconName::Folder
                                })
                                .size_4()
                                .text_color(ui::palette(this.prefs.light).amber),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(14.))
                                    .text_ellipsis()
                                    .child(folder.name),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_1()
                                    .rounded_sm()
                                    .text_size(px(11.))
                                    .font_family("Bahnschrift")
                                    .text_color(muted)
                                    .child(if folder.count > 0 {
                                        number(folder.count)
                                    } else {
                                        String::new()
                                    }),
                            )
                            .on_click(move |_, _, cx| {
                                let _ =
                                    browse_owner.update(cx, |app, cx| app.browse(path.clone(), cx));
                            })
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .flex_1()
        .min_h_0();
        let source_count = self
            .info
            .as_ref()
            .map(|i| number(i.total_files))
            .unwrap_or_else(|| "…".into());
        let content_view = if self.prefs.grid {
            self.grid_view(window, cx)
        } else {
            DataTable::new(&self.table)
                .with_size(gpui_kit::component::Size::Size(px(56.)))
                .stripe(true)
                .bordered(false)
                .into_any_element()
        };
        let selected = self
            .selected
            .or(self.playback.id)
            .and_then(|id| self.track(id));
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(background)
            .font_family("Microsoft YaHei UI")
            .text_size(px(16.))
            .text_color(cx.theme().foreground)
            .id("workspace")
            .on_mouse_move(cx.listener(|app, event: &MouseMoveEvent, window, cx| {
                app.move_drag(event, window, cx);
                if let Some((start, width)) = app.sidebar_resize {
                    let maximum =
                        (f32::from(window.viewport_size().width) - 700.).clamp(200., 500.);
                    app.prefs.sidebar_width =
                        (width + f32::from(event.position.x - start)).clamp(200., maximum);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|app, event: &MouseUpEvent, _, cx| {
                    app.finish_file_gesture(event.position, cx);
                    if app.sidebar_resize.take().is_some() {
                        app.save_preferences();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|app, _, _, _| {
                    app.drag_candidate = None;
                    if app.sidebar_resize.take().is_some() {
                        app.save_preferences();
                    }
                }),
            )
            .child(
                TitleBar::new().h(px(46.)).child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(ui::studio_mark(26., self.prefs.light))
                        .child(
                            div()
                                .text_size(px(17.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("声库"),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(muted)
                                .child("声音素材工作台"),
                        ),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .w(px(self.prefs.sidebar_width))
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .p_3()
                            .gap_3()
                            .bg(sidebar)
                            .border_r_1()
                            .border_color(border)
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(16.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child("素材库"),
                                    )
                                    .child(
                                        Button::new("add-folder")
                                            .accessibility_label("添加素材文件夹")
                                            .outline()
                                            .small()
                                            .icon(IconName::Plus)
                                            .tooltip("添加素材文件夹")
                                            .on_click(cx.listener(|app, _, window, cx| {
                                                app.choose_folders(window, cx)
                                            })),
                                    ),
                            )
                            .child(
                                Button::new("all-library")
                                    .ghost()
                                    .h(px(44.))
                                    .w_full()
                                    .justify_start()
                                    .rounded_lg()
                                    .icon(IconName::Library)
                                    .selected(self.scope.is_empty() && !self.favorites_only)
                                    .child(
                                        div()
                                            .w_full()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child("全部素材")
                                            .child(ui::chip(
                                                source_count.clone(),
                                                self.prefs.light,
                                            )),
                                    )
                                    .on_click(cx.listener(|app, _, _, cx| {
                                        app.selected_directory = None;
                                        app.scope.clear();
                                        app.query.clear();
                                        app.matching_query.clear();
                                        app.favorites_only = false;
                                        app.tag_filter = "全部标签".into();
                                        app.type_filter = None;
                                        app.min_seconds = None;
                                        app.max_seconds = None;
                                        app.metadata_status = None;
                                        app.query_new(cx);
                                    })),
                            )
                            .child(
                                Button::new("favorite-library")
                                    .ghost()
                                    .h(px(42.))
                                    .w_full()
                                    .justify_start()
                                    .rounded_lg()
                                    .selected(self.favorites_only)
                                    .icon(IconName::Heart)
                                    .label("我的收藏")
                                    .on_click(cx.listener(|app, _, _, cx| {
                                        app.selected_directory = None;
                                        app.favorites_only = true;
                                        app.scope = "all".into();
                                        app.query_new(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .pt_3()
                                    .border_t_1()
                                    .border_color(palette.soft_line)
                                    .text_size(px(12.))
                                    .text_color(muted)
                                    .child(if self.matching_query.is_empty() {
                                        "已添加目录"
                                    } else {
                                        "匹配文件夹"
                                    }),
                            )
                            .child(tree)
                            .child(
                                Button::new("remove-root")
                                    .outline()
                                    .icon(IconName::Trash)
                                    .small()
                                    .label(if self.directory_removal_pending {
                                        "正在移除…"
                                    } else {
                                        "移除选中目录"
                                    })
                                    .disabled(
                                        self.selected_directory.is_none()
                                            || self.directory_removal_pending,
                                    )
                                    .on_click(cx.listener(|app, _, window, cx| {
                                        app.remove_selected_root(window, cx)
                                    })),
                            )
                            .when_some(self.directory_removal_status.clone(), |sidebar, status| {
                                sidebar
                                    .child(div().text_size(px(12.)).text_color(muted).child(status))
                            })
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .items_center()
                                    .border_t_1()
                                    .border_color(border)
                                    .pt_3()
                                    .text_size(px(12.))
                                    .text_color(muted)
                                    .child(format!("{} 个素材文件夹", self.roots.len()))
                                    .child(
                                        Button::new("refresh-library")
                                            .disabled(self.directory_removal_pending)
                                            .accessibility_label("刷新索引")
                                            .ghost()
                                            .small()
                                            .icon(IconName::RefreshCw)
                                            .tooltip("刷新索引")
                                            .on_click(
                                                cx.listener(|app, _, _, cx| {
                                                    app.refresh_library(cx)
                                                }),
                                            ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .id("sidebar-divider")
                            .w(px(5.))
                            .h_full()
                            .flex_shrink_0()
                            .cursor_col_resize()
                            .hover(|s| s.bg(border))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|app, event: &MouseDownEvent, _, cx| {
                                    app.sidebar_resize =
                                        Some((event.position.x, app.prefs.sidebar_width));
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .bg(background)
                            .p_4()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .flex_shrink_0()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_3()
                                                    .child(
                                                        div()
                                                            .text_size(px(21.))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .child(if self.query.is_empty() {
                                                                "素材浏览"
                                                            } else {
                                                                "搜索结果"
                                                            }),
                                                    )
                                                    .when(self.total > 0, |row| {
                                                        row.child(ui::chip(
                                                            format!(
                                                                "{} 条素材",
                                                                number(self.total)
                                                            ),
                                                            self.prefs.light,
                                                        ))
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(muted)
                                                    .text_ellipsis()
                                                    .child(if !self.query.is_empty() {
                                                        "来自全部素材".to_string()
                                                    } else {
                                                        format!("来自 {scope_label}")
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                Button::new("theme-toggle")
                                                    .accessibility_label("切换主题")
                                                    .outline()
                                                    .rounded_lg()
                                                    .icon(if self.prefs.light {
                                                        IconName::Moon
                                                    } else {
                                                        IconName::Sun
                                                    })
                                                    .tooltip("切换主题")
                                                    .on_click(cx.listener(|app, _, window, cx| {
                                                        app.toggle_theme(window, cx)
                                                    })),
                                            )
                                            .child(
                                                Button::new("settings")
                                                    .accessibility_label("设置")
                                                    .outline()
                                                    .rounded_lg()
                                                    .icon(IconName::Settings)
                                                    .tooltip("设置")
                                                    .on_click(cx.listener(|app, _, window, cx| {
                                                        app.settings_dialog(window, cx)
                                                    })),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .flex_shrink_0()
                                    .child(self.render_search_box(cx))
                                    .child(
                                        Button::new("search-submit")
                                            .primary()
                                            .h(px(44.))
                                            .min_w(px(90.))
                                            .rounded_lg()
                                            .icon(IconName::Search)
                                            .label("搜索")
                                            .on_click(cx.listener(|app, _, _, cx| app.submit(cx))),
                                    ),
                            )
                            .child(
                                div()
                                    .min_h(px(38.))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .text_size(px(13.))
                                            .text_color(muted)
                                            .child(
                                                Icon::new(if self.prefs.grid {
                                                    IconName::LayoutGrid
                                                } else {
                                                    IconName::List
                                                })
                                                .size_4(),
                                            )
                                            .child(if self.prefs.grid {
                                                "素材卡片"
                                            } else {
                                                "素材列表"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                Button::new("filter-favorites")
                                                    .outline()
                                                    .selected(self.favorites_only)
                                                    .small()
                                                    .icon(IconName::Heart)
                                                    .accessibility_label("筛选收藏素材")
                                                    .tooltip("筛选收藏素材")
                                                    .when(!compact, |button| {
                                                        button.label(if self.favorites_only {
                                                            "已收藏"
                                                        } else {
                                                            "收藏"
                                                        })
                                                    })
                                                    .on_click(cx.listener(|app, _, _, cx| {
                                                        app.favorites_only = !app.favorites_only;
                                                        if app.query.is_empty()
                                                            && app.scope.is_empty()
                                                        {
                                                            app.scope = "all".into();
                                                        }
                                                        app.query_new(cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("tag-filter-menu")
                                                    .outline()
                                                    .small()
                                                    .icon(IconName::Tag)
                                                    .accessibility_label("按标签筛选")
                                                    .tooltip(self.tag_filter.clone())
                                                    .when(!compact, |button| {
                                                        button.label(self.tag_filter.clone())
                                                    })
                                                    .on_click(cx.listener(|app, _, window, cx| {
                                                        app.tags_dialog(window, cx)
                                                    })),
                                            )
                                            .child(
                                                Button::new("filter-dialog")
                                                    .outline()
                                                    .small()
                                                    .icon(IconName::SlidersHorizontal)
                                                    .accessibility_label("更多筛选")
                                                    .when(!compact, |button| button.label("筛选"))
                                                    .tooltip("更多筛选")
                                                    .on_click(cx.listener(|app, _, window, cx| {
                                                        app.filter_dialog(window, cx)
                                                    })),
                                            )
                                            .child(
                                                Button::new("view-mode")
                                                    .outline()
                                                    .small()
                                                    .icon(if self.prefs.grid {
                                                        IconName::List
                                                    } else {
                                                        IconName::LayoutGrid
                                                    })
                                                    .accessibility_label("切换列表或网格")
                                                    .tooltip("切换列表或网格")
                                                    .when(!compact, |button| {
                                                        button.label(if self.prefs.grid {
                                                            "列表"
                                                        } else {
                                                            "网格"
                                                        })
                                                    })
                                                    .on_click(cx.listener(|app, _, _, cx| {
                                                        app.prefs.grid = !app.prefs.grid;
                                                        app.save_preferences();
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                Button::new("edit-selected")
                                                    .outline()
                                                    .small()
                                                    .icon(IconName::FileText)
                                                    .accessibility_label("编辑标签和备注")
                                                    .tooltip("编辑标签和备注")
                                                    .when(!compact, |button| {
                                                        button.label("标签 / 备注")
                                                    })
                                                    .disabled(selected.is_none())
                                                    .on_click(cx.listener(|app, _, window, cx| {
                                                        app.edit_dialog(window, cx)
                                                    })),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .bg(surface)
                                    .border_1()
                                    .border_color(palette.line)
                                    .rounded_lg()
                                    .overflow_hidden()
                                    .child(content_view),
                            )
                            .child(
                                div()
                                    .h(px(24.))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .border_t_1()
                                    .border_color(border)
                                    .text_size(px(11.))
                                    .text_color(muted)
                                    .child(self.message.clone())
                                    .child(
                                        Button::new("index-errors")
                                            .ghost()
                                            .small()
                                            .label(format!("读取问题 {}", self.errors.len()))
                                            .on_click(cx.listener(|app, _, window, cx| {
                                                app.errors_dialog(window, cx)
                                            })),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }
}

struct WorkspaceBody {
    owner: WeakEntity<Workspace>,
    _subscription: Subscription,
}
impl Render for WorkspaceBody {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match self.owner.upgrade() {
            Some(owner) => owner.update(cx, |app, cx| app.render_body(window, cx)),
            None => div().into_any_element(),
        }
    }
}
impl Workspace {
    fn render_footer(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(self.prefs.light);
        let compact = f32::from(window.viewport_size().width) < 1250.;
        let selected = self
            .selected
            .or(self.playback.id)
            .and_then(|id| self.track(id));
        let current_name = self
            .playback
            .id
            .and_then(|id| self.track(id))
            .or_else(|| selected.clone())
            .map(|row| row.name.clone())
            .unwrap_or_else(|| "选择一个声音开始试听".into());
        div()
            .h(px(104.))
            .flex_shrink_0()
            .px_4()
            .py_3()
            .border_t_1()
            .border_color(p.line)
            .bg(p.sidebar)
            .flex()
            .items_center()
            .gap_4()
            .child(
                div()
                    .w(px(if compact { 230. } else { 300. }))
                    .flex_shrink_0()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .size_12()
                            .flex_shrink_0()
                            .rounded_lg()
                            .bg(p.accent_wash)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(IconName::Headphones)
                                    .size_6()
                                    .text_color(p.accent),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_ellipsis()
                                    .child(current_name),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_size(px(12.))
                                    .text_color(p.muted)
                                    .child(div().size(px(5.)).rounded_full().bg(
                                        if self.playback.playing {
                                            p.accent
                                        } else {
                                            p.muted
                                        },
                                    ))
                                    .child(if self.playback.loading {
                                        "正在载入试听…".to_string()
                                    } else {
                                        format!("{} · ↑↓ 切歌", self.prefs.audition.label())
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_shrink_0()
                    .child(
                        Button::new("previous-track")
                            .accessibility_label("上一条素材")
                            .ghost()
                            .rounded_full()
                            .icon(IconName::ChevronLeft)
                            .tooltip("上一条素材")
                            .on_click(cx.listener(|app, _, _, cx| app.step(-1, cx))),
                    )
                    .child(
                        Button::new("play-toggle")
                            .accessibility_label("播放或暂停")
                            .primary()
                            .rounded_full()
                            .h(px(44.))
                            .w(px(44.))
                            .icon(if self.playback.playing {
                                IconName::Pause
                            } else {
                                IconName::Play
                            })
                            .disabled(selected.is_none() && self.playback.id.is_none())
                            .on_click(cx.listener(|app, _, _, cx| app.toggle_playback(cx))),
                    )
                    .child(
                        Button::new("next-track")
                            .accessibility_label("下一条素材")
                            .ghost()
                            .rounded_full()
                            .icon(IconName::ChevronRight)
                            .tooltip("下一条素材")
                            .on_click(cx.listener(|app, _, _, cx| app.step(1, cx))),
                    ),
            )
            .child(self.player_clock.clone())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .flex_shrink_0()
                    .p_1()
                    .rounded_lg()
                    .border_1()
                    .border_color(p.soft_line)
                    .child(
                        Button::new("loop-track")
                            .ghost()
                            .small()
                            .icon(IconName::Repeat)
                            .selected(self.prefs.loop_track)
                            .accessibility_label("单条循环")
                            .tooltip("单条循环")
                            .when(!compact, |button| button.label("循环"))
                            .on_click(cx.listener(|app, _, _, cx| {
                                app.prefs.loop_track = !app.prefs.loop_track;
                                app.audio.looping(app.prefs.loop_track);
                                app.save_preferences();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("auto-next")
                            .ghost()
                            .small()
                            .icon(IconName::ListMusic)
                            .selected(self.prefs.auto_next)
                            .accessibility_label("播完自动下一条")
                            .tooltip("播完自动下一条")
                            .when(!compact, |button| button.label("连播"))
                            .on_click(cx.listener(|app, _, _, cx| {
                                app.prefs.auto_next = !app.prefs.auto_next;
                                app.save_preferences();
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_shrink_0()
                    .child(Icon::new(IconName::Volume2).size_4().text_color(p.muted))
                    .child(
                        div()
                            .w(px(if compact { 80. } else { 110. }))
                            .child(Slider::new(&self.volume_slider)),
                    )
                    .child(
                        div()
                            .w(px(30.))
                            .font_family("Bahnschrift")
                            .text_size(px(11.))
                            .text_color(p.muted)
                            .child(format!("{}%", (self.prefs.volume * 100.).round() as u32)),
                    ),
            )
            .child(
                Button::new("favorite-selected")
                    .accessibility_label("切换素材收藏")
                    .ghost()
                    .icon(IconName::Heart)
                    .selected(selected.as_ref().is_some_and(|row| row.favorite))
                    .disabled(selected.is_none())
                    .on_click(cx.listener(|app, _, _, cx| app.toggle_favorite(cx))),
            )
            .into_any_element()
    }
}
impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::metrics::count("workspace_renders");
        if let Some(FirstSearchPage::Ready(started)) = self.first_search_page {
            self.first_search_page = None;
            let version = self.scope_version;
            let weak = cx.entity().downgrade();
            // A cold count or folder match can reread the entire candidate
            // set. Let the first page get a frame before launching either.
            window.on_next_frame(move |_, cx| {
                let _ = weak.update(cx, |app, cx| {
                    if app.scope_version == version {
                        app.start_search_details(started, cx);
                    }
                });
            });
        }
        let body = self.body.clone();
        // GPUI's subtree replay does not rebuild AccessKit nodes. Keep the
        // accessibility tree live while a screen reader / UIA client is active.
        let body = if window.is_a11y_active() {
            body.into_any_element()
        } else {
            body.cached(StyleRefinement::default().flex_1().min_h_0().w_full())
                .into_any_element()
        };
        let footer = self.render_footer(window, cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .font_family("Microsoft YaHei UI")
            .text_size(px(16.))
            .text_color(cx.theme().foreground)
            .key_context("SoundLibrary")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::navigation_keys))
            .on_action(cx.listener(|app, _: &TogglePlayback, _, cx| app.toggle_playback(cx)))
            .on_action(cx.listener(|app, _: &FocusSearch, window, cx| {
                app.search.focus_handle(cx).focus(window, cx)
            }))
            .on_action(cx.listener(|app, _: &PreviousTrack, _, cx| app.step(-1, cx)))
            .on_action(cx.listener(|app, _: &NextTrack, _, cx| app.step(1, cx)))
            .on_action(cx.listener(|app, _: &ClearSearch, window, cx| app.clear_search(window, cx)))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(body),
            )
            .child(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LibraryFolder, PlaybackStatus, parse_tags, playback_fraction, request_folder,
        search_ancestor_expansion_ids,
    };
    use std::time::Duration;

    fn folder(path: &str) -> LibraryFolder {
        LibraryFolder {
            id: format!("folder:{path}"),
            name: path.rsplit('/').next().unwrap_or(path).to_string(),
            path: path.to_string(),
            source_path: None,
            count: 1,
            has_children: true,
            is_root: false,
            available: true,
        }
    }

    #[test]
    fn played_wave_fraction_tracks_current_item_and_keeps_pause_position() {
        let paused = PlaybackStatus {
            id: Some(7),
            playing: false,
            position: 2.5,
            seconds: 10.0,
            ..Default::default()
        };
        assert_eq!(
            playback_fraction(&paused, 7, Duration::from_millis(100)),
            0.25
        );
        assert_eq!(
            playback_fraction(&paused, 8, Duration::from_millis(100)),
            0.0
        );
        assert_eq!(
            playback_fraction(&PlaybackStatus::default(), 7, Duration::from_millis(100)),
            0.0
        );

        let looped = PlaybackStatus {
            id: Some(7),
            playing: true,
            position: 0.0,
            seconds: 10.0,
            ..Default::default()
        };
        assert_eq!(playback_fraction(&looped, 7, Duration::ZERO), 0.0);
    }

    #[test]
    fn playing_waveform_interpolates_between_audio_samples_and_pause_stays_fixed() {
        let playing = PlaybackStatus {
            id: Some(7),
            playing: true,
            position: 2.5,
            seconds: 10.0,
            ..Default::default()
        };
        assert!((playback_fraction(&playing, 7, Duration::from_millis(40)) - 0.254).abs() < 0.001);
        assert!((playback_fraction(&playing, 7, Duration::from_millis(500)) - 0.265).abs() < 0.001);
    }

    #[test]
    fn tag_editor_splits_common_delimiters_and_deduplicates_case_insensitively() {
        assert_eq!(
            parse_tags(" 女声,科幻，ambient; Ambient；配音\n"),
            vec!["女声", "科幻", "ambient", "配音"]
        );
    }

    #[test]
    fn search_tree_expands_all_ancestors_but_leaves_matching_folder_collapsible() {
        let roots = vec![folder("S:/library")];
        let matching = vec![folder("S:/library/parent/亲情紧张")];
        let expanded = search_ancestor_expansion_ids(&matching, &roots);
        assert!(expanded.contains("match:S:/library"));
        assert!(expanded.contains("match:S:/library/parent"));
        assert!(!expanded.contains("match:S:/library/parent/亲情紧张"));
    }

    #[test]
    fn selected_folder_scopes_search_while_the_default_remains_library_wide() {
        assert_eq!(request_folder("亲情紧张", "", None), "all");
        assert_eq!(
            request_folder(
                "亲情紧张",
                "S:/library/亲情紧张",
                Some("S:/library/亲情紧张")
            ),
            "S:/library/亲情紧张"
        );
    }
}
