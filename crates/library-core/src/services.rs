//! Service boundary for scan and warmup orchestration.
//!
//! `library::SCAN_GATE` + `ScanGuard` already form the process-wide single-flight
//! scan service; the warmup handle + progress mutex form the warmup task state
//! machine (`idle|starting|running|completed|failed|cancelled`). This module
//! names those boundaries so the command layer only validates arguments and
//! delegates here — without rewriting the large `library.rs` implementation.

use std::path::PathBuf;

use crate::library::{
    self, IndexReport, IndexRequest, LibraryState, MetadataSource, MetadataWarmupHandle,
    MetadataWarmupProgress,
};

/// Index scanning: single-flight build, root registration, and reconcile.
pub struct ScanService;

impl ScanService {
    /// Scan one or more roots into `database_path` (acquires `SCAN_GATE`).
    pub fn run(database_path: PathBuf, roots: Vec<PathBuf>) -> Result<IndexReport, String> {
        library::build_index_roots(database_path, roots)
    }

    /// Single-root scan kept for the legacy `index_library` command shape.
    pub fn run_request(request: IndexRequest) -> Result<IndexReport, String> {
        library::build_index(request)
    }

    /// Collect the metadata sources that still need duration/waveform work.
    pub fn collect_metadata_sources(
        database_path: &std::path::Path,
        roots: &[PathBuf],
    ) -> Result<Vec<MetadataSource>, String> {
        library::collect_pending_metadata_sources(database_path, roots)
    }
}

/// Metadata warmup: task status machine around start / status / cancel / run.
pub struct WarmupService;

impl WarmupService {
    pub fn start(state: &LibraryState) -> Result<MetadataWarmupProgress, String> {
        library::warmup_service_start(state)
    }

    pub fn status(state: &LibraryState) -> Result<MetadataWarmupProgress, String> {
        library::warmup_service_status(state)
    }

    pub fn cancel(state: &LibraryState) -> Result<MetadataWarmupProgress, String> {
        library::warmup_service_cancel(state)
    }

    /// Blocking worker body; callers spawn it off the UI thread.
    pub fn run(database_path: PathBuf, sources: Vec<MetadataSource>, handle: MetadataWarmupHandle) {
        library::run_metadata_warmup(database_path, sources, handle)
    }
}
