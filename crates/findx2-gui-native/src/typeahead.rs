//! Keyboard type-ahead buffer for file lists (600 ms window, repeated-prefix
//! cycling). Pure state machine so timing and cycling are unit tested.
pub const BUFFER_MS: u64 = 600;

#[derive(Debug, Default)]
pub struct TypeAhead {
    buffer: String,
    last_ms: Option<u64>,
    prev_char: Option<char>,
    /// 当前查询中已定位到的候选序号（重复前缀时 +1）。
    pub cursor: usize,
}

/// 本地没有命中时是否给出「在当前目录中搜索」建议：
/// 只在目录页、连续输入达到 3 个字符后出现。
pub fn suggest_scoped_search(query: &str, directory: bool, local_matches: usize) -> Option<String> {
    (directory && local_matches == 0 && query.chars().count() >= 3)
        .then(|| query.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeAheadQuery {
    pub text: String,
    /// 同一个首字母在缓冲过期后再次按下：跳到下一个候选。
    pub cycle: bool,
}

impl TypeAhead {
    pub fn is_active_at(&self, now_ms: u64) -> bool {
        self.last_ms
            .is_some_and(|last| now_ms.saturating_sub(last) <= BUFFER_MS)
            && !self.buffer.is_empty()
    }

    pub fn text(&self) -> &str {
        &self.buffer
    }

    pub fn cancel(&mut self) {
        self.buffer.clear();
        self.last_ms = None;
        self.prev_char = None;
        self.cursor = 0;
    }

    /// 输入一个可打印字符。返回 null 表示不拦截（例如纯空白）。
    pub fn input(&mut self, ch: char, now_ms: u64) -> Option<TypeAheadQuery> {
        if ch.is_whitespace() || ch.is_control() {
            return None;
        }
        let active = self.is_active_at(now_ms);
        let expired = self.last_ms.is_none() || now_ms.saturating_sub(self.last_ms.unwrap()) > BUFFER_MS;
        let mut cycle = false;
        if !active {
            // 缓冲已过期：同一个字母重复按下 = 在候选中循环。
            cycle = self.prev_char == Some(ch);
            self.buffer.clear();
            self.buffer.push(ch);
            self.cursor = 0;
        } else {
            self.buffer.push(ch);
            self.cursor = 0;
        }
        let _ = expired;
        self.last_ms = Some(now_ms);
        self.prev_char = Some(ch);
        Some(TypeAheadQuery {
            text: self.buffer.clone(),
            cycle,
        })
    }

    /// Backspace 编辑当前缓冲；删空即取消。
    pub fn backspace(&mut self, now_ms: u64) -> Option<TypeAheadQuery> {
        if !self.is_active_at(now_ms) {
            self.cancel();
            return None;
        }
        self.buffer.pop();
        self.cursor = 0;
        if self.buffer.is_empty() {
            self.cancel();
            return None;
        }
        self.last_ms = Some(now_ms);
        Some(TypeAheadQuery {
            text: self.buffer.clone(),
            cycle: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_expires_after_600ms() {
        let mut t = TypeAhead::default();
        assert_eq!(t.input('a', 0).unwrap().text, "a");
        assert_eq!(t.input('b', 400).unwrap().text, "ab");
        assert_eq!(t.input('c', 1001).unwrap().text, "c");
        assert!(!t.is_active_at(1602));
    }

    #[test]
    fn repeated_prefix_cycles_when_expired() {
        let mut t = TypeAhead::default();
        let first = t.input('b', 0).unwrap();
        assert_eq!(first, TypeAheadQuery { text: "b".into(), cycle: false });
        // 窗口内是正常追加。
        let second = t.input('b', 300).unwrap();
        assert_eq!(second.text, "bb");
        assert!(!second.cycle);
        t.cancel();
        assert_eq!(t.input('b', 5000).unwrap().cycle, false);
        // 过期后同一个首字母 → 循环。
        assert!(t.input('b', 6000).unwrap().cycle);
        // 不同首字母开新查询。
        assert!(!t.input('c', 7000).unwrap().cycle);
    }

    #[test]
    fn backspace_edits_and_empties_cancel() {
        let mut t = TypeAhead::default();
        t.input('a', 0);
        t.input('b', 100);
        assert_eq!(t.backspace(200).unwrap().text, "a");
        assert!(t.backspace(300).is_none());
        assert!(!t.is_active_at(300));
    }

    #[test]
    fn scoped_search_suggestion_needs_three_chars_and_no_local_match() {
        assert_eq!(suggest_scoped_search("ab", true, 0), None);
        assert_eq!(suggest_scoped_search("abc", true, 1), None);
        assert_eq!(suggest_scoped_search("abc", false, 0), None);
        assert_eq!(suggest_scoped_search("abc", true, 0), Some("abc".into()));
        assert_eq!(suggest_scoped_search("照片", true, 0), None);
        assert_eq!(suggest_scoped_search("照片墙", true, 0), Some("照片墙".into()));
    }

    #[test]
    fn whitespace_and_controls_are_not_intercepted() {
        let mut t = TypeAhead::default();
        assert!(t.input(' ', 0).is_none());
        assert!(t.input('\t', 0).is_none());
    }
}
