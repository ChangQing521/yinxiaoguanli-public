#[derive(Default)]
pub struct HistoryMenu {
    pub open: bool,
    pub selected: Option<usize>,
}
impl HistoryMenu {
    pub fn show(&mut self) {
        self.open = true;
        self.selected = None;
    }
    pub fn close(&mut self) {
        self.open = false;
        self.selected = None;
    }
    pub fn navigate(&mut self, count: usize, delta: isize) {
        self.open = true;
        self.selected = if count == 0 {
            None
        } else {
            let current =
                self.selected
                    .map(|i| i as isize)
                    .unwrap_or(if delta > 0 { -1 } else { 0 });
            Some((current + delta).rem_euclid(count as isize) as usize)
        };
    }
}
pub fn matches(history: &[String], query: &str) -> Vec<String> {
    let query = query.trim().to_lowercase();
    history
        .iter()
        .filter(|item| query.is_empty() || item.to_lowercase().contains(&query))
        .cloned()
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filtering_retains_recent_order_and_navigation_wraps_without_empty_selection() {
        let history = vec!["水滴".into(), "NV".into(), "雨水".into()];
        assert_eq!(matches(&history, " 水 "), vec!["水滴", "雨水"]);
        assert_eq!(matches(&history, "nv"), vec!["NV"]);
        let mut menu = HistoryMenu::default();
        menu.navigate(2, 1);
        assert_eq!(menu.selected, Some(0));
        menu.navigate(2, -1);
        assert_eq!(menu.selected, Some(1));
        menu.navigate(0, 1);
        assert_eq!(menu.selected, None);
        menu.close();
        assert!(!menu.open);
    }
}
