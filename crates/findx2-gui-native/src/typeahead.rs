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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeAheadQuery {
    pub text: String,
    /// 同一个首字母再次按下（窗口内或过期后）：跳到下一个候选。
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
        let mut cycle = false;
        if !active {
            // 缓冲已过期：同一个字母重复按下 = 在候选中循环。
            cycle = self.prev_char == Some(ch);
            self.buffer.clear();
            self.buffer.push(ch);
            self.cursor = 0;
        } else if !self.buffer.is_empty() && self.buffer.chars().all(|c| c == ch) {
            // 窗口内再按同一个字母：保持单字母前缀，循环跳到下一个匹配。
            // 单字母或一串相同字母（首字母跳转）都按循环处理，不追加成 ff/ffff。
            cycle = true;
            self.buffer.clear();
            self.buffer.push(ch);
        } else {
            // 窗口内换成另一个字母：新的首字母跳转，不追加成前缀（AB）。
            cycle = false;
            self.buffer.clear();
            self.buffer.push(ch);
            self.cursor = 0;
        }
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
        let second = t.input('b', 400).unwrap();
        assert_eq!(second.text, "b");
        assert!(!second.cycle);
        assert_eq!(t.input('c', 1001).unwrap().text, "c");
        assert!(!t.is_active_at(1602));
    }

    #[test]
    fn repeated_same_letter_cycles_inside_the_window() {
        let mut t = TypeAhead::default();
        let first = t.input('f', 0).unwrap();
        assert_eq!(first, TypeAheadQuery { text: "f".into(), cycle: false });
        let second = t.input('f', 80).unwrap();
        assert_eq!(second, TypeAheadQuery { text: "f".into(), cycle: true });
        let third = t.input('f', 160).unwrap();
        assert_eq!(third, TypeAheadQuery { text: "f".into(), cycle: true });
        // 一串相同字母再按一次，仍然保持单字母前缀并循环。
        t.buffer = "fffff".into();
        t.last_ms = Some(200);
        t.prev_char = Some('f');
        let after_run = t.input('f', 280).unwrap();
        assert_eq!(after_run, TypeAheadQuery { text: "f".into(), cycle: true });
    }

    #[test]
    fn different_letter_starts_a_new_first_letter_jump() {
        let mut t = TypeAhead::default();
        assert_eq!(t.input('a', 0).unwrap().text, "a");
        let second = t.input('b', 100).unwrap();
        assert_eq!(second, TypeAheadQuery { text: "b".into(), cycle: false });
        let third = t.input('c', 200).unwrap();
        assert_eq!(third, TypeAheadQuery { text: "c".into(), cycle: false });
    }

    #[test]
    fn repeated_prefix_cycles_when_expired() {
        let mut t = TypeAhead::default();
        let first = t.input('b', 0).unwrap();
        assert_eq!(first, TypeAheadQuery { text: "b".into(), cycle: false });
        // 窗口内再按同一字母也是循环，不再追加。
        let second = t.input('b', 300).unwrap();
        assert_eq!(second, TypeAheadQuery { text: "b".into(), cycle: true });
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
        t.input('a', 100);
        assert!(t.backspace(200).is_none());
        assert!(!t.is_active_at(200));
    }

    #[test]
    fn whitespace_and_controls_are_not_intercepted() {
        let mut t = TypeAhead::default();
        assert!(t.input(' ', 0).is_none());
        assert!(t.input('\t', 0).is_none());
    }
}
