#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod assets;
mod audio_engine;
#[cfg(feature = "diagnostics")]
mod directory_diagnostics;
mod file_gesture;
mod metrics;
mod native_drag;
mod platform;
mod play_queue;
mod player_clock;
mod preferences;
mod results;
mod search_history;
#[cfg(feature = "diagnostics")]
mod tag_diagnostics;
mod ui;
mod waveform;
mod workspace;

#[cfg(feature = "diagnostics")]
use gpui_kit::component::WindowExt;
use gpui_kit::component::{Theme, ThemeMode, TitleBar};
use gpui_kit::*;
use workspace::Workspace;

fn main() {
    metrics::init();
    let args = std::env::args().collect::<Vec<_>>();
    #[cfg(feature = "diagnostics")]
    if args.iter().any(|arg| arg == "--directory-ui") {
        assert!(
            args.iter().any(|arg| arg == "--exercise-ui"),
            "--directory-ui requires --exercise-ui output.json"
        );
        directory_diagnostics::prepare_fixture();
    }
    #[cfg(feature = "diagnostics")]
    if args.iter().any(|arg| arg == "--tag-ui") {
        assert!(
            args.iter().any(|arg| arg == "--exercise-ui"),
            "--tag-ui requires --exercise-ui output.json"
        );
        tag_diagnostics::prepare_fixture();
    }
    if let Some(index) = args.iter().position(|a| a == "--backend-report") {
        let output = args
            .get(index + 1)
            .map(std::path::PathBuf::from)
            .expect("--backend-report requires a path");
        let result = backend_report();
        let value = match result {
            Ok(value) => value,
            Err(error) => serde_json::json!({"error":error}),
        };
        std::fs::write(output, serde_json::to_vec_pretty(&value).unwrap())
            .expect("save backend report");
        return;
    }
    let snapshot = args
        .iter()
        .position(|a| a == "--snapshot")
        .and_then(|i| args.get(i + 1))
        .map(std::path::PathBuf::from);
    #[cfg(feature = "diagnostics")]
    let exercise = args
        .iter()
        .position(|a| a == "--exercise-ui")
        .and_then(|i| args.get(i + 1))
        .map(std::path::PathBuf::from);
    #[cfg(not(feature = "diagnostics"))]
    let exercise: Option<std::path::PathBuf> = None;
    let query = args
        .iter()
        .position(|a| a == "--query")
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_else(|| "水".into());
    if snapshot.is_some() || exercise.is_some() {
        unsafe {
            std::env::set_var("SOUND_LIBRARY_NATIVE_SNAPSHOT", "1");
        }
    }
    if let Ok(paths) = sound_library_core::storage::paths() {
        let _ = std::fs::create_dir_all(&paths.temporary_directory);
        unsafe {
            std::env::set_var("TEMP", &paths.temporary_directory);
            std::env::set_var("TMP", &paths.temporary_directory);
        }
    }
    let prefs = preferences::Preferences::load();
    gpui_kit::application()
        .with_assets(assets::NativeAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            Theme::change(
                if prefs.light {
                    ThemeMode::Light
                } else {
                    ThemeMode::Dark
                },
                None,
                cx,
            );
            Theme::global_mut(cx).font_family = "Microsoft YaHei UI".into();
            Theme::global_mut(cx).font_size = px(16.);
            set_palette(prefs.light, cx);
            cx.bind_keys([
                KeyBinding::new("space", workspace::TogglePlayback, Some("SoundLibrary")),
                KeyBinding::new("ctrl-f", workspace::FocusSearch, Some("SoundLibrary")),
                KeyBinding::new("ctrl-left", workspace::PreviousTrack, Some("SoundLibrary")),
                KeyBinding::new("ctrl-right", workspace::NextTrack, Some("SoundLibrary")),
            ]);
            let preview_size = if args.iter().any(|a| a == "--compact") { size(px(1050.), px(720.)) } else { size(px(1440.), px(900.)) };
            let bounds = Bounds::centered(None, preview_size, cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(1050.), px(680.))),
                ..TitleBar::window_options()
            };
            let options = WindowOptions {
                show: snapshot.is_none() && exercise.is_none(),
                ..options
            };
            let (handle, view) = gpui_kit::open_window(options, cx, |window, cx| {
                window.set_window_title("声库 · 原生版");
                cx.new(|cx| Workspace::new(window, cx))
            })
            .expect("open sound library window");
            if snapshot.is_none() && exercise.is_none() {
                cx.activate(true);
            }
            #[cfg(feature = "diagnostics")]
            if let Some(path) = snapshot {
                let query = query.clone();
                let view = view.clone();
                cx.spawn(async move |cx| {
                    let mut submitted = false;
                    let mut frames = 0;
                    for _ in 0..200 {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(100))
                            .await;
                        let done = handle
                            .update(cx, |_, window, cx| {
                                if !view.read(cx).ready {
                                    return false;
                                }
                                if !submitted {
                                    // A hidden Windows window can retain the display's
                                    // initial extent until an explicit resize arrives.
                                    window.resize(preview_size);
                                    view.update(cx, |view, cx| {
                                        view.diagnostic_query(&query, window, cx)
                                    });
                                    submitted = true;
                                    return false;
                                }
                                if view.read(cx).rows.is_empty() {
                                    return false;
                                }
                                let _ = window.draw(cx);
                                frames += 1;
                                if frames == 4 {
                                    view.update(cx, |view, cx| view.diagnostic_fit_columns(window, cx));
                                }
                                if frames == 12 && std::env::args().any(|arg| arg == "--history-open") {
                                    view.update(cx, |view, cx| view.diagnostic_history_preview(window, cx));
                                }
                                if frames < 60 {
                                    return false;
                                }
                                let _ = window.draw(cx);
                                let image = window
                                    .render_to_image()
                                    .expect("capture native renderer framebuffer");
                                image.save(&path).expect("save native screenshot");
                                std::fs::write(
                                    path.with_extension("json"),
                                    serde_json::to_vec_pretty(&view.read(cx).diagnostic_report(cx))
                                        .unwrap(),
                                )
                                .expect("save native UI report");
                                true
                            })
                            .unwrap_or(true);
                        if done {
                            break;
                        }
                    }
                    let _ = cx.update(|cx| cx.quit());
                })
                .detach();
            }
            #[cfg(feature = "diagnostics")]
            if let Some(path) = exercise {
                cx.spawn(async move |cx| {
                    let mut actions = vec!["scroll", "folder", "search", "hover", "manual", "pause", "seek", "resume", "page", "clear"];
                    if std::env::args().any(|a| a == "--stress-ui") {
                        actions.splice(4..4,["hover_exit","hover_return"]);
                        actions.insert(7,"playing_browse");
                    }
                    if std::env::args().any(|a| a == "--paging-ui") {
                        actions=vec!["folder","sort_name","deep","deep_next","sort_duration","deep","deep_next","return_top","search","hover","manual","playing_browse","queue_next","queue_previous","pause","seek","resume","page","clear"];
                    }
                    if std::env::args().any(|a| a == "--audition-ui") {
                        actions=vec!["hover","hover_move","hover_exit","gesture_click","clear_search","history_replay","manual","clear_search"];
                    }
                    if std::env::args().any(|a| a == "--history-ui") {
                        actions=vec!["history_open","history_down","history_accept","history_open","history_escape","history_open","history_remove"];
                    }
                    let directories = std::env::args().any(|a| a == "--directory-ui");
                    let tag_ui = std::env::args().any(|a| a == "--tag-ui");
                    if directories {
                        actions = vec!["directory_root", "directory_open", "directory_cancel", "directory_open", "directory_confirm", "directory_expand", "directory_child", "directory_open", "directory_confirm", "directory_refresh", "directory_stale", "directory_open", "directory_confirm", "directory_expand", "directory_only_child", "directory_open", "directory_confirm", "directory_root", "directory_open", "directory_keyboard_confirm"];
                    }
                    if tag_ui {
                        actions = vec!["tag_tree_expand", "tag_tree_collapse", "tag_focus_workspace", "tag_down", "tag_down_again", "tag_up", "tag_open", "tag_input", "tag_add", "tag_save", "tag_cross_search", "tag_edit_again", "tag_outside", "tag_escape_open", "tag_escape", "tag_play", "tag_pause", "tag_context"];
                    }
                    let mut submitted = false;
                    let mut stage = 0usize;
                    let mut frames = 0;
                    let mut checks = Vec::new();
                    for _ in 0..800 {
                        cx.background_executor().timer(std::time::Duration::from_millis(100)).await;
                        let done = handle.update(cx, |_, window, cx| {
                            if !view.read(cx).ready { return false; }
                            if !submitted {
                                view.update(cx, |view, cx| view.diagnostic_query(if directories { "" } else if tag_ui { "女声" } else { "水" }, window, cx));
                                submitted = true;
                                return false;
                            }
                            let _ = window.draw(cx);
                            frames += 1;
                            if frames < 20 { return false; }
                            let mut report = view.read(cx).diagnostic_report(cx);
                            report["interaction"] = view.read(cx).diagnostic_interaction_report(cx);
                            report["dialogOpen"] = window.has_active_dialog(cx).into();
                            if directories || tag_ui {
                                let prefix = if directories { "directory-ui" } else { "tag-ui" };
                                window.render_to_image().expect("capture native UI regression frame").save(path.with_file_name(format!("{prefix}-stage-{stage}.png"))).expect("save native UI regression frame");
                            }
                            checks.push(serde_json::json!({"after":if stage == 0 { "initial" } else { actions[stage-1] },"state":report}));
                            if stage == actions.len() { return true; }
                            if directories {
                                directory_diagnostics::act(actions[stage], &view, window, cx);
                            } else if tag_ui {
                                tag_diagnostics::act(actions[stage], &view, window, cx);
                            } else {
                                view.update(cx, |view, cx| view.diagnostic_action(actions[stage], window, cx));
                            }
                            frames = 0; stage += 1;
                            false
                        }).unwrap_or(true);
                        if done { break; }
                    }
                    let _ = cx.update(|cx| cx.quit());
                    std::fs::write(path, serde_json::to_vec_pretty(&checks).unwrap()).expect("save native interaction diagnostics");
                }).detach();
            }
            #[cfg(not(feature = "diagnostics"))]
            {
                let _ = (snapshot, query, handle, view);
                cx.activate(true);
            }
        });
}

pub fn set_palette(light: bool, cx: &mut App) {
    ui::apply_theme(light, cx);
}

fn backend_report() -> Result<serde_json::Value, String> {
    let started = std::time::Instant::now();
    let library = sound_library_core::NativeLibrary::open_default()?;
    let info = library.info()?;
    let roots = library.folders(None)?;
    let mut request = sound_library_core::library::SearchRequest {
        generation: Some(1),
        after_id: None,
        page_cursor: None,
        query: "水".into(),
        folder: "all".into(),
        tag: String::new(),
        favorite_only: false,
        type_filter: None,
        min_seconds: None,
        max_seconds: None,
        metadata_status: None,
        limit: Some(32),
        offset: None,
        sort: Some("relevance".into()),
    };
    let search = library.search(&request)?;
    let ids = search.tracks.iter().map(|r| r.id).collect::<Vec<_>>();
    let waveforms = library.waveforms(&ids, true, 1)?;
    let filename_only = search
        .tracks
        .iter()
        .all(|r| r.name.to_lowercase().contains('水'));
    let browse = if let Some(root) = roots.first() {
        request.generation = Some(2);
        request.query.clear();
        request.folder = root.path.clone();
        Some(library.search(&request)?)
    } else {
        None
    };
    Ok(
        serde_json::json!({"nativeBackend":true,"hasTauriOrWebView":false,"files":info.total_files,"roots":roots,"matchingWaterSounds":search.total,"filenameOnlySearch":filename_only,"cachedWaveforms":waveforms.records.len(),"signedEnvelopes":waveforms.records.iter().all(|r|r.waveform_min.len()==r.waveform_max.len()&&r.waveform_points>0),"folderBrowseTotal":browse.map(|b|b.total),"elapsedMs":started.elapsed().as_millis()}),
    )
}
