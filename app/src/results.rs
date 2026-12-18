use sound_library_core::{
    library::{SearchRequest, SearchResponse, TrackRecord},
    paging::{CURSOR_EXPIRED, PageCursor, Revision},
};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    ops::Range,
    sync::Arc,
};

pub const PAGE_SIZE: usize = 200;
pub const PAGE_BUDGET: usize = 12;
const ANCHOR_BUDGET: usize = 512;

/// A global-indexed, bounded row model. Evicted rows remain addressable by
/// page anchors; the scrollbar represents all results, not resident objects.
#[derive(Clone, Default)]
pub struct ResultPages {
    pages: BTreeMap<usize, Arc<Vec<Arc<TrackRecord>>>>,
    anchors: BTreeMap<usize, PageCursor>,
    lru: VecDeque<usize>,
    indices: HashMap<i64, usize>,
    pub total: Option<usize>,
    end: Option<usize>,
    pub high_water: usize,
    pub revision: Option<Revision>,
}

#[cfg(test)]
mod tests {
    use super::{PAGE_BUDGET, PAGE_SIZE, ResultPages};
    use sound_library_core::{
        library::{SearchRequest, SearchResponse, TrackRecord},
        paging::{CURSOR_EXPIRED, PageCursor, Revision},
    };
    pub fn query() -> SearchRequest {
        SearchRequest {
            generation: None,
            after_id: None,
            page_cursor: None,
            query: "water".into(),
            folder: "all".into(),
            tag: String::new(),
            favorite_only: false,
            type_filter: None,
            min_seconds: None,
            max_seconds: None,
            metadata_status: None,
            limit: Some(200),
            offset: Some(0),
            sort: Some("name".into()),
        }
    }
    fn page(start: usize, revision: Revision) -> SearchResponse {
        let tracks = (start..start + PAGE_SIZE)
            .map(|i| TrackRecord {
                id: (i + 1) as i64,
                name: format!("track-{i:06}"),
                path: String::new(),
                folder: String::new(),
                file_type: "WAV".into(),
                duration: "00:01".into(),
                seconds: 1.,
                note: String::new(),
                tags: vec![],
                favorite: false,
                color: String::new(),
                waveform: vec![],
                waveform_min: vec![],
                waveform_max: vec![],
                waveform_points: 0,
                waveform_ready: false,
                source_path: None,
                metadata_status: "ready".into(),
                metadata_error: None,
            })
            .collect();
        SearchResponse {
            tracks,
            total: 100_000,
            next_cursor: None,
            next_page_cursor: Some(PageCursor {
                id: (start + PAGE_SIZE) as i64,
                sort: "name".into(),
                name: Some(format!("track-{:06}", start + PAGE_SIZE - 1)),
                seconds: Some(1.),
                filter: String::new(),
                revision,
            }),
            revision: Some(revision),
            has_more: true,
        }
    }
    #[test]
    fn long_browsing_retains_global_indexes_but_bounds_resident_objects() {
        let mut pages = ResultPages::default();
        for p in 0..100 {
            let start = p * PAGE_SIZE;
            pages
                .insert(start, page(start, Revision::default()), start..start + 20)
                .unwrap();
            assert!(pages.resident_count() <= PAGE_SIZE * PAGE_BUDGET);
            assert_eq!(pages.get(start).unwrap().id, (start + 1) as i64);
        }
        assert_eq!(pages.row_count(), 100_000);
        assert!(pages.get(0).is_none());
        assert_eq!(pages.index_of(20_000), Some(19_999));
        let request = pages.request_at(query(), 20_000);
        assert!(request.page_cursor.is_some());
        assert_eq!(request.offset, Some(0));
        pages
            .insert(0, page(0, Revision::default()), 0..20)
            .unwrap();
        assert_eq!(pages.get(0).unwrap().id, 1);
        assert!(pages.resident_count() <= PAGE_SIZE * PAGE_BUDGET);
    }
    #[test]
    fn queue_snapshot_isolated_from_browser_changes_and_edits() {
        let mut view = ResultPages::default();
        view.insert(0, page(0, Revision::default()), 0..20).unwrap();
        let queue = super::super::play_queue::PlayQueue::new(query(), view.clone(), 10, 1);
        view.update(11, |row| row.favorite = true);
        view = ResultPages::default();
        view.insert(8000, page(8000, Revision::default()), 8000..8020)
            .unwrap();
        assert_eq!(queue.request.query, "water");
        assert_eq!(queue.current, 10);
        assert_eq!(queue.pages.get(10).unwrap().id, 11);
        assert!(!queue.pages.get(10).unwrap().favorite);
        assert_eq!(view.get(8000).unwrap().id, 8001);
    }
    #[test]
    fn changed_revision_is_rejected_before_mixing_new_rows() {
        let mut pages = ResultPages::default();
        pages
            .insert(0, page(0, Revision::default()), 0..20)
            .unwrap();
        let revision = Revision {
            files: 1,
            ..Revision::default()
        };
        assert_eq!(
            pages.insert(200, page(200, revision), 0..20).unwrap_err(),
            CURSOR_EXPIRED
        );
        assert_eq!(pages.resident_count(), 200);
        assert!(pages.get(200).is_none());
    }
}
impl ResultPages {
    pub fn row_count(&self) -> usize {
        self.total.or(self.end).unwrap_or_else(|| {
            if self.high_water == 0 {
                0
            } else {
                self.high_water.saturating_add(PAGE_SIZE)
            }
        })
    }
    pub fn resident_count(&self) -> usize {
        self.pages.values().map(|p| p.len()).sum()
    }
    pub fn has_page(&self, start: usize) -> bool {
        self.pages.contains_key(&start)
    }
    pub fn get(&self, index: usize) -> Option<&Arc<TrackRecord>> {
        self.pages
            .get(&(index / PAGE_SIZE * PAGE_SIZE))
            .and_then(|p| p.get(index % PAGE_SIZE))
    }
    pub fn index_of(&self, id: i64) -> Option<usize> {
        self.indices.get(&id).copied()
    }
    pub fn track(&self, id: i64) -> Option<Arc<TrackRecord>> {
        self.index_of(id).and_then(|i| self.get(i).cloned())
    }
    pub fn resident_rows(&self) -> Vec<Arc<TrackRecord>> {
        self.pages
            .values()
            .flat_map(|p| p.iter().cloned())
            .collect()
    }
    pub fn loaded_in(&self, range: Range<usize>) -> Vec<i64> {
        range.filter_map(|i| self.get(i).map(|r| r.id)).collect()
    }
    pub fn touch(&mut self, range: Range<usize>) {
        for page in Self::page_starts(range) {
            if self.pages.contains_key(&page) {
                self.lru.retain(|p| *p != page);
                self.lru.push_back(page);
            }
        }
    }
    pub fn page_starts(range: Range<usize>) -> Vec<usize> {
        if range.is_empty() {
            return vec![];
        }
        (range.start / PAGE_SIZE..=(range.end - 1) / PAGE_SIZE)
            .map(|p| p * PAGE_SIZE)
            .collect()
    }
    pub fn request_at(&self, mut request: SearchRequest, start: usize) -> SearchRequest {
        request.limit = Some(PAGE_SIZE as u32);
        request.after_id = None;
        request.page_cursor = None;
        request.offset = Some(start.min(u32::MAX as usize) as u32);
        if let Some((anchor, cursor)) = self.anchors.range(..=start).next_back() {
            let distance = start - anchor;
            if distance <= PAGE_SIZE * 4 {
                request.page_cursor = Some(cursor.clone());
                request.offset = Some(distance as u32);
            }
        }
        request
    }
    pub fn insert(
        &mut self,
        start: usize,
        result: SearchResponse,
        protected: Range<usize>,
    ) -> Result<(), String> {
        if let (Some(old), Some(new)) = (&self.revision, &result.revision) {
            if old != new {
                return Err(CURSOR_EXPIRED.into());
            }
        }
        self.revision = result.revision;
        let length = result.tracks.len();
        self.high_water = self.high_water.max(start + length);
        if !result.has_more {
            self.end = Some(start + length);
        }
        if result.total >= 0 {
            self.total = Some(result.total as usize);
        }
        if let Some(cursor) = result.next_page_cursor {
            self.anchors.insert(start + length, cursor);
        }
        while self.anchors.len() > ANCHOR_BUDGET {
            let victim = self
                .anchors
                .keys()
                .copied()
                .filter(|key| *key != start && *key != start + length)
                .max_by_key(|key| key.abs_diff(protected.start));
            if let Some(victim) = victim {
                self.anchors.remove(&victim);
            } else {
                break;
            }
        }
        if let Some(old) = self.pages.get(&start) {
            for row in old.iter() {
                self.indices.remove(&row.id);
            }
        }
        for (index, row) in result.tracks.iter().enumerate() {
            self.indices.insert(row.id, start + index);
        }
        self.pages.insert(
            start,
            Arc::new(result.tracks.into_iter().map(Arc::new).collect()),
        );
        self.lru.retain(|p| *p != start);
        self.lru.push_back(start);
        let pinned = Self::page_starts(protected)
            .into_iter()
            .collect::<HashSet<_>>();
        while self.pages.len() > PAGE_BUDGET {
            let victim = self
                .lru
                .iter()
                .copied()
                .find(|p| !pinned.contains(p))
                .or_else(|| self.lru.front().copied());
            if let Some(victim) = victim {
                self.lru.retain(|p| *p != victim);
                if let Some(old) = self.pages.remove(&victim) {
                    for row in old.iter() {
                        self.indices.remove(&row.id);
                    }
                }
            } else {
                break;
            }
        }
        Ok(())
    }
    pub fn update(&mut self, id: i64, edit: impl FnOnce(&mut TrackRecord)) {
        if let Some(index) = self.index_of(id) {
            if let Some(page) = self.pages.get_mut(&(index / PAGE_SIZE * PAGE_SIZE)) {
                if let Some(row) = Arc::make_mut(page).get_mut(index % PAGE_SIZE) {
                    edit(Arc::make_mut(row));
                }
            }
        }
    }
}
