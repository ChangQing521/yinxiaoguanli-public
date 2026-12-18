use crate::results::ResultPages;
use sound_library_core::library::SearchRequest;

/// The query/order captured at manual playback, independent of browser state.
pub struct PlayQueue {
    pub request: SearchRequest,
    pub pages: ResultPages,
    pub current: usize,
    pub version: u64,
    pub loading: Option<(u64, usize)>,
    pub pending: Option<usize>,
    pub invalidated: bool,
}
impl PlayQueue {
    pub fn new(
        mut request: SearchRequest,
        pages: ResultPages,
        current: usize,
        version: u64,
    ) -> Self {
        request.generation = None;
        request.after_id = None;
        request.page_cursor = None;
        request.offset = Some(0);
        Self {
            request,
            pages,
            current,
            version,
            loading: None,
            pending: None,
            invalidated: false,
        }
    }
}
