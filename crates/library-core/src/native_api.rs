use super::*;

/// Typed, in-process access to the original index and signed waveform cache.
#[derive(Clone)]
pub struct NativeLibrary {
    state: Arc<LibraryState>,
}

impl NativeLibrary {
    pub fn open_default() -> Result<Self, String> {
        Self::open(crate::storage::paths()?.database_path)
    }

    pub fn open(database_path: PathBuf) -> Result<Self, String> {
        let connection =
            Connection::open(filesystem_path(&database_path)).map_err(database_error)?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(database_error)?;
        connection.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-65536; PRAGMA mmap_size=268435456;").map_err(database_error)?;
        ensure_index_schema(&connection)?;
        ensure_local_state_schema(&connection)?;
        crate::paging::ensure_schema(&connection)?;
        validate_source_schema(&connection)?;
        let roots = stored_library_roots(&connection)?;
        ensure_search_index_ready(&connection, &roots)?;
        mark_interrupted_runs(&connection)?;
        let state = Arc::new(LibraryState::default());
        *state.query_path.lock().map_err(|_| "查询路径锁已损坏")? = Some(database_path.clone());
        *state.database.lock().map_err(|_| "索引锁已损坏")? = Some(LibraryDatabase {
            connection,
            root_path: roots.first().cloned(),
            database_path,
        });
        Ok(Self { state })
    }

    pub fn info(&self) -> Result<LibraryInfo, String> {
        library_info(&self.state)
    }

    pub fn roots(&self) -> Result<Vec<PathBuf>, String> {
        let state: &LibraryState = &self.state;
        with_database(&state, |database| {
            stored_library_roots(&database.connection)
        })
    }

    pub fn folders(&self, parent: Option<&str>) -> Result<Vec<LibraryFolder>, String> {
        let _foreground = crate::waveform_warmup::InteractiveGuard::new();
        with_query_reader(
            &self.state,
            &self.state.tree_reader,
            None,
            |database, _| match parent {
                Some(parent) => folder_children(&database.connection, parent),
                None => root_folders(database),
            },
        )
    }

    pub fn matching_folders(
        &self,
        query: &str,
        generation: u64,
    ) -> Result<Vec<LibraryFolder>, String> {
        let token = self.state.folder_queries.begin(Some(generation))?;
        let _foreground = crate::waveform_warmup::InteractiveGuard::new();
        with_query_reader(
            &self.state,
            &self.state.folder_reader,
            Some((&self.state.folder_queries, &token)),
            |database, _| search_folder_matches(&database.connection, query, None),
        )
    }

    pub fn search(&self, request: &SearchRequest) -> Result<SearchResponse, String> {
        let token = self.state.track_queries.begin(request.generation)?;
        let _foreground = crate::waveform_warmup::InteractiveGuard::new();
        with_query_reader(
            &self.state,
            &self.state.track_reader,
            Some((&self.state.track_queries, &token)),
            |database, counts| search_database_cached(database, request, Some(counts)),
        )
    }

    pub fn cancel_queries(&self) {
        self.state.track_queries.cancel(None);
        self.state.folder_queries.cancel(None);
        self.state.count_queries.cancel(None);
    }

    pub fn search_page(&self, request: &SearchRequest) -> Result<SearchResponse, String> {
        let token = self.state.track_queries.begin(request.generation)?;
        let _foreground = crate::waveform_warmup::InteractiveGuard::new();
        with_query_reader(
            &self.state,
            &self.state.track_reader,
            Some((&self.state.track_queries, &token)),
            |db, counts| search_database_parts(db, request, Some(counts), false, false),
        )
    }

    pub fn search_count(&self, request: &SearchRequest) -> Result<i64, String> {
        let token = self.state.count_queries.begin(request.generation)?;
        with_query_reader(
            &self.state,
            &self.state.count_reader,
            Some((&self.state.count_queries, &token)),
            |db, counts| {
                search_database_parts(db, request, Some(counts), true, true).map(|r| r.total)
            },
        )
    }

    pub fn queue_page(&self, request: &SearchRequest) -> Result<SearchResponse, String> {
        let token = self.state.queue_queries.begin(request.generation)?;
        let _foreground = crate::waveform_warmup::InteractiveGuard::new();
        with_query_reader(
            &self.state,
            &self.state.queue_reader,
            Some((&self.state.queue_queries, &token)),
            |db, counts| search_database_parts(db, request, Some(counts), false, false),
        )
    }
    pub fn cancel_queue(&self) {
        self.state.queue_queries.cancel(None);
    }
    pub fn cancel_page(&self) {
        self.state.track_queries.cancel(None);
    }

    pub fn waveforms(
        &self,
        ids: &[i64],
        cache_only: bool,
        request_id: u64,
    ) -> Result<WaveformResponse, String> {
        let task = self.state.decodes.begin(Some(request_id))?;
        let _permit = if cache_only {
            None
        } else {
            Some(crate::foreground::decode_budget().acquire(&task.cancelled)?)
        };
        let _foreground = (!cache_only).then(crate::waveform_warmup::InteractiveGuard::new);
        let (path, sources) = with_query_reader(
            &self.state,
            &self.state.waveform_source_reader,
            None,
            |database, _| {
                let roots = stored_library_roots(&database.connection)?;
                let mut statement = database
                    .connection
                    .prepare_cached(
                        "SELECT relative_path,size_bytes,mtime_ns FROM files WHERE id=?1",
                    )
                    .map_err(database_error)?;
                let mut sources = Vec::new();
                for id in ids.iter().take(64) {
                    if task.cancelled.load(Ordering::SeqCst) {
                        return Err(crate::foreground::CANCELLED.into());
                    }
                    let source = statement
                        .query_row(params![id], |row| {
                            let key: String = row.get(0)?;
                            Ok(MetadataSource {
                                track_id: *id,
                                path: resolve_source_path(&roots, &key),
                                size_bytes: row.get(1)?,
                                mtime_ns: row.get(2)?,
                            })
                        })
                        .optional()
                        .map_err(database_error)?;
                    if let Some(source) = source {
                        sources.push(source);
                    }
                }
                Ok((database.database_path.clone(), sources))
            },
        )?;
        if cache_only {
            let mut reader = self
                .state
                .waveform_reader
                .lock()
                .map_err(|_| "波形读取锁已损坏")?;
            read_waveform_batch(&mut reader, &path, &sources, LIST_WAVEFORM_POINTS)
        } else {
            load_waveform_batch_cancellable(
                path,
                sources,
                LIST_WAVEFORM_POINTS,
                false,
                Some(&task.cancelled),
            )
        }
    }

    pub fn cancel_waveforms(&self, request_id: u64) {
        self.state.decodes.cancel(request_id);
    }

    pub fn favorite(&self, id: i64) -> Result<bool, String> {
        toggle_favorite(&self.state, id)
    }
    pub fn note(&self, id: i64, note: String) -> Result<(), String> {
        update_note(&self.state, id, note)
    }
    pub fn tags(&self) -> Result<Vec<TagSummary>, String> {
        list_tags(&self.state)
    }
    pub fn set_tags(&self, id: i64, tags: Vec<String>) -> Result<(), String> {
        update_tags(&self.state, id, tags)
    }
    pub fn rename_tag(&self, from: String, to: String) -> Result<(), String> {
        rename_tag(&self.state, from, to)
    }
    pub fn delete_tag(&self, tag: String) -> Result<(), String> {
        delete_tag(&self.state, tag)
    }
    pub fn errors(&self) -> Result<Vec<IndexErrorRecord>, String> {
        list_index_errors(&self.state, Some(500))
    }
    pub fn clear_errors(&self) -> Result<(), String> {
        clear_index_errors(&self.state)
    }
    pub fn warmup(&self) -> Result<MetadataWarmupProgress, String> {
        warmup_service_status(&self.state)
    }
    pub fn start_waveforms(&self) -> Result<MetadataWarmupProgress, String> {
        start_waveform_warmup_impl(&&*self.state, true)
    }
    pub fn pause_waveforms(&self) -> Result<MetadataWarmupProgress, String> {
        pause_waveform_warmup(&self.state)
    }
    pub fn resume_waveforms_if_enabled(&self) -> Result<(), String> {
        if crate::storage::precompute_enabled()? {
            start_waveform_warmup_impl(&&*self.state, false)?;
        }
        Ok(())
    }

    pub fn import(&self, roots: Vec<PathBuf>, auto_cache: bool) -> Result<IndexReport, String> {
        let state: &LibraryState = &self.state;
        cancel_existing_warmup(&state)?;
        crate::storage::set_precompute_enabled(auto_cache)?;
        let path = self.info()?.database_path;
        let mut import = crate::waveform_warmup::ImportFinishGuard(None);
        if auto_cache {
            let handle = MetadataWarmupHandle {
                cancel: Arc::new(AtomicBool::new(false)),
                progress: Arc::new(Mutex::new(MetadataWarmupProgress {
                    kind: "waveform".into(),
                    status: "starting".into(),
                    message: Some("正在导入素材并生成波形…".into()),
                    ..Default::default()
                })),
            };
            *self.state.warmup.lock().map_err(|_| "后台任务锁已损坏")? = Some(handle.clone());
            let (queue, _) =
                crate::waveform_warmup::ImportWaveformQueue::spawn(PathBuf::from(&path), handle);
            import.0 = Some(queue);
        }
        let result =
            build_index_roots_with_waveforms(PathBuf::from(&path), roots, import.0.as_ref(), None);
        import.finish(result.is_ok());
        let report = result?;
        {
            let mut database = self.state.database.lock().map_err(|_| "索引锁已损坏")?;
            let database = database.as_mut().ok_or("索引未打开")?;
            database.root_path = stored_library_roots(&database.connection)?.first().cloned();
            *self
                .state
                .query_path
                .lock()
                .map_err(|_| "查询路径锁已损坏")? = Some(database.database_path.clone());
        }
        Ok(report)
    }

    pub fn refresh(&self) -> Result<IndexReport, String> {
        self.import(self.roots()?, crate::storage::precompute_enabled()?)
    }

    pub fn remove_root(&self, root: String) -> Result<LibraryInfo, String> {
        remove_library_root(&self.state, root)
    }

    pub fn remove_directory(&self, folder_key: String) -> Result<LibraryInfo, String> {
        cancel_existing_warmup(&&*self.state)?;
        let _scan_guard = ScanGuard::try_acquire()?;
        self.cancel_queries();
        self.cancel_queue();
        let cleanup = {
            let mut database = self.state.database.lock().map_err(|_| "索引库锁已损坏")?;
            let database = database.as_mut().ok_or("素材库尚未初始化")?;
            let cleanup = super::directory_removal::remove_directory_index(database, &folder_key)?;
            database.root_path = stored_library_roots(&database.connection)?.first().cloned();
            cleanup
        };
        cleanup.schedule();
        self.info()
    }

    pub fn move_data(
        &self,
        destination: PathBuf,
    ) -> Result<crate::storage::StorageSettings, String> {
        migrate_storage_directory(&&*self.state, destination.to_string_lossy().into_owned())
    }
}
