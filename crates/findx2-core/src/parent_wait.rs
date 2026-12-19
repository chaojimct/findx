//! 父目录晚到等候表（W8）。
//!
//! MFT / 远程目录枚举可能乱序到达：子目录先于父 FRN 被读到。旧拓扑做法在
//! 末尾发现环或缺失父目录就读不出来，整卷建库失败。这里提供有界等候表：
//! - 父 FRN 未到达的子目录先挂起，父到达后按原顺序重链；
//! - 根目录（`parent_id == 0`）立即成为就绪根；
//! - 末尾仍未等到父的孤儿挂到根下（降级仍可搜索，不丢失条目）；
//! - 环（A→B→A / 自父）按最小 FRN 断环挂根，绝不无限循环；
//! - 重复 FRN 只保留第一条，防止冲突覆盖。

use std::collections::{HashMap, VecDeque};

/// 拓扑解析结果。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WaitStats {
    /// 直接挂到根下的孤儿数（父 FRN 从未出现）。
    pub orphans: usize,
    /// 因自父/环被断环挂到根下的条目数。
    pub cycle_breaks: usize,
    /// 重复 FRN 被丢弃的条目数。
    pub duplicates: usize,
    /// 因为父晚到而被重链（挂起后重新出队）的条目数。
    pub reattached: usize,
}

/// 有序拓扑：`(原条目下标, 父条目下标 Option<usize>)`，保证父在前。
/// `order[i]` 是原输入下标；`parent[i]` 是已解析出的原输入下标或根 `None`。
#[derive(Debug, Default, Clone)]
pub struct WaitTopology {
    pub order: Vec<usize>,
    pub parent: Vec<Option<usize>>,
    pub stats: WaitStats,
}

/// 父目录晚到等候表。仅保存轻量索引，不复制条目。
pub struct ParentWaitTable {
    /// 已见 FRN -> 原输入下标（重复 FRN 保留第一次）。
    seen: HashMap<u64, usize>,
    /// 等待父 FRN 的孩子：父 FRN -> 输入下标列表（保持到达顺序）。
    waiting: HashMap<u64, Vec<usize>>,
    /// 已就绪的根输入下标。
    roots: Vec<usize>,
    /// 原输入 FRN（按输入下标）。
    frns: Vec<u64>,
    /// 原输入父 FRN（按输入下标）。
    parents: Vec<u64>,
    dup_count: usize,
}

impl ParentWaitTable {
    pub fn with_capacity(n: usize) -> Self {
        Self {
            seen: HashMap::with_capacity(n),
            waiting: HashMap::new(),
            roots: Vec::new(),
            frns: Vec::with_capacity(n),
            parents: Vec::with_capacity(n),
            dup_count: 0,
        }
    }

    /// 插入一条目录（`frn`, `parent_frn`）；父子到达顺序任意。
    /// 返回该条目是否被接纳（重复 FRN 返回 false）。
    pub fn insert(&mut self, frn: u64, parent_frn: u64) -> bool {
        if self.seen.contains_key(&frn) {
            self.dup_count += 1;
            return false;
        }
        let idx = self.frns.len();
        self.seen.insert(frn, idx);
        self.frns.push(frn);
        self.parents.push(parent_frn);
        if parent_frn == 0 || parent_frn == frn {
            // 真正根 / 自父（自父在统计中断环）；其余一律先挂等候表，
            // 即使父 FRN 已出现在输入里，也要等父真正展开后随父出队。
            self.roots.push(idx);
        } else {
            self.waiting.entry(parent_frn).or_default().push(idx);
        }
        true
    }

    /// 完成解析：BFS 展开已就绪树，随后处理挂起孤儿与环。
    pub fn resolve(mut self) -> WaitTopology {
        let mut out = WaitTopology::default();
        out.stats.duplicates = self.dup_count;
        // 自父条目在 insert 时被当作根，但计入断环。
        for (idx, &p) in self.parents.iter().enumerate() {
            if p == self.frns[idx] && !self.frns.is_empty() {
                out.stats.cycle_breaks += 1;
            }
        }
        let mut visited = vec![false; self.frns.len()];
        let mut queue: VecDeque<usize> = self.roots.iter().copied().collect();
        // 真正根（parent==0）优先，自父根靠后，保证顺序确定。
        queue.make_contiguous().sort_by_key(|&i| (self.parents[i] != 0, self.frns[i]));

        // 从队列展开一棵子树（迭代，避免深目录爆栈）。
        fn expand_queue(
            queue: &mut VecDeque<usize>,
            seen: &HashMap<u64, usize>,
            waiting: &mut HashMap<u64, Vec<usize>>,
            frns: &[u64],
            parents: &[u64],
            visited: &mut [bool],
            out: &mut WaitTopology,
            count_reattached: bool,
            forced_root: Option<usize>,
        ) {
            while let Some(idx) = queue.pop_front() {
                if visited[idx] {
                    continue;
                }
                let p = parents[idx];
                let parent_in = if forced_root == Some(idx) || p == 0 || p == frns[idx] {
                    None
                } else {
                    seen.get(&p).copied()
                };
                visited[idx] = true;
                out.parent.push(parent_in);
                out.order.push(idx);
                if let Some(kids) = waiting.remove(&frns[idx]) {
                    for k in kids {
                        if !visited[k] {
                            if count_reattached {
                                out.stats.reattached += 1;
                            }
                            queue.push_back(k);
                        }
                    }
                }
            }
        }

        expand_queue(
            &mut queue,
            &self.seen,
            &mut self.waiting,
            &self.frns,
            &self.parents,
            &mut visited,
            &mut out,
            true,
            None,
        );

        // 剩余未访问：父缺失或处于环中。按 FRN 升序逐个断环挂根并展开子树。
        let mut rest: Vec<usize> = (0..self.frns.len()).filter(|&i| !visited[i]).collect();
        rest.sort_by_key(|&i| self.frns[i]);
        for seed in rest {
            if visited[seed] {
                continue;
            }
            let p = self.parents[seed];
            let in_cycle = self.seen.get(&p).is_some_and(|&pi| !visited[pi]);
            if in_cycle {
                // 选择环中最小的尚未访问 FRN 作为断点（sorted 保证最小者先处理）。
                let mut cur = seed;
                let mut min = seed;
                let mut steps = 0usize;
                while steps <= self.frns.len() {
                    let cp = self.parents[cur];
                    let Some(&pi) = self.seen.get(&cp) else { break };
                    if visited[pi] {
                        break;
                    }
                    if self.frns[pi] < self.frns[min] {
                        min = pi;
                    }
                    if pi == seed {
                        break;
                    }
                    cur = pi;
                    steps += 1;
                }
                if seed != min {
                    continue;
                }
                out.stats.cycle_breaks += 1;
            } else {
                out.stats.orphans += 1;
            }
            queue.push_back(seed);
            expand_queue(
                &mut queue,
                &self.seen,
                &mut self.waiting,
                &self.frns,
                &self.parents,
                &mut visited,
                &mut out,
                false,
                Some(seed),
            );
        }
        out
    }
}

/// 便捷入口：对任意 `(frn, parent_frn)` 序列一次完成解析。
pub fn resolve_parent_order(items: &[(u64, u64)]) -> WaitTopology {
    let mut t = ParentWaitTable::with_capacity(items.len());
    for &(frn, parent) in items {
        t.insert(frn, parent);
    }
    t.resolve()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_of_order_mft_reattaches_children() {
        // 乱序：孙、子、父、根全部倒序到达。
        let items = vec![(4, 3), (3, 2), (2, 1), (1, 0)];
        let topo = resolve_parent_order(&items);
        assert_eq!(topo.order, vec![3, 2, 1, 0]);
        // 原输入下标: 3=根(1,parent0), 2=(2,parent1), 1=(3,parent2), 0=(4,parent3)
        let idx_of = |orig: usize| topo.order.iter().position(|&i| i == orig).unwrap();
        assert!(idx_of(3) < idx_of(2));
        assert!(idx_of(2) < idx_of(1));
        assert!(idx_of(1) < idx_of(0));
        assert_eq!(topo.stats.orphans, 0);
        assert_eq!(topo.stats.reattached, 3); // 2、3、4 均在父到达后由等候表重链
        // 父指针正确
        for (pos, &orig) in topo.order.iter().enumerate() {
            let expected_parent_orig = match items[orig].1 {
                0 => None,
                p => items.iter().position(|&(f, _)| f == p),
            };
            let got = topo.parent[pos];
            assert_eq!(got, expected_parent_orig);
        }
    }

    #[test]
    fn orphan_is_attached_to_root_without_failure() {
        let items = vec![(1, 0), (50, 999), (51, 50)];
        let topo = resolve_parent_order(&items);
        assert_eq!(topo.order.len(), 3);
        assert_eq!(topo.stats.orphans, 1);
        let pos50 = topo.order.iter().position(|&i| i == 1).unwrap();
        let pos51 = topo.order.iter().position(|&i| i == 2).unwrap();
        assert!(topo.parent[pos50].is_none());
        assert_eq!(topo.parent[pos51], Some(pos50));
        assert!(pos50 < pos51);
    }

    #[test]
    fn cycles_and_self_parent_break_deterministically() {
        let items = vec![(1, 0), (7, 8), (8, 9), (9, 7), (10, 10), (11, 8)];
        let topo = resolve_parent_order(&items);
        assert_eq!(topo.order.len(), items.len());
        assert!(topo.stats.cycle_breaks >= 2); // 3-cycle + self-parent
        // 不丢条目, 父指针（原输入下标）映射到拓扑位置后必须早于子项（无环）
        for (pos, &orig) in topo.order.iter().enumerate() {
            if let Some(parent_orig) = topo.parent[pos] {
                let pi = topo.order.iter().position(|&x| x == parent_orig).unwrap();
                assert!(pi < pos, "parent must precede child for orig {orig}");
            }
        }
        // 子 11（orig 5）应跟随 8（orig 2）
        let p11 = topo.order.iter().position(|&i| i == 5).unwrap();
        assert_eq!(topo.parent[p11], Some(2));
    }

    #[test]
    fn duplicate_frn_keeps_first() {
        let items = vec![(1, 0), (2, 0), (2, 1)];
        let topo = resolve_parent_order(&items);
        assert_eq!(topo.order.len(), 2);
        assert_eq!(topo.stats.duplicates, 1);
        assert!(topo.order.contains(&0) && topo.order.contains(&1));
    }
}