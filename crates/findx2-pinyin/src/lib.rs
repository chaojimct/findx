#![allow(
    dead_code,
    unused_imports,
    unused_variables,
    unused_mut,
    unused_assignments,
    unused_must_use,
    unused_unsafe,
    unused_doc_comments,
    deprecated,
    unreachable_patterns,
    unreachable_code,
    duplicate_macro_attributes,
    forgetting_copy_types,
    clippy::field_reassign_with_default,
    clippy::doc_lazy_continuation,
    clippy::manual_is_multiple_of,
    clippy::chunks_exact_to_as_chunks,
    clippy::type_complexity,
    clippy::too_many_arguments,
    clippy::unnecessary_cast,
    clippy::redundant_closure,
    clippy::useless_conversion,
    clippy::manual_div_ceil,
    clippy::needless_range_loop,
    clippy::needless_return,
    clippy::needless_borrow,
    clippy::unnecessary_map_or,
    clippy::unnecessary_sort_by,
    clippy::suspicious_open_options,
    clippy::extend_with_drain,
    clippy::ptr_arg,
    clippy::explicit_counter_loop,
    clippy::manual_clamp,
    clippy::derivable_impls,
    clippy::bool_assert_comparison,
    clippy::manual_is_ascii_check,
    clippy::cloned_ref_to_slice_refs,
    clippy::collapsible_if,
    clippy::single_char_add_str,
    clippy::manual_range_contains,
    clippy::useless_vec,
    clippy::drain_collect,
    clippy::useless_format,
    clippy::explicit_auto_deref,
    clippy::items_after_test_module,
    clippy::empty_line_after_doc_comments,
    clippy::manual_contains,
    clippy::redundant_locals,
    clippy::manual_inspect,
    clippy::single_match,
    clippy::byte_char_slices,
    clippy::identity_op,
    clippy::manual_ignore_case_cmp,
    clippy::clone_on_copy,
    clippy::manual_checked_ops,
    clippy::manual_str_repeat,
    clippy::manual_pattern_char_comparison,
    clippy::match_single_binding,
    clippy::needless_bool,
    clippy::collapsible_match,
    clippy::manual_repeat_n,
    clippy::let_and_return,
    clippy::possible_missing_else,
    clippy::question_mark,
    clippy::needless_borrows_for_generic_args,
    clippy::if_same_then_else,
    clippy::large_enum_variant,
    clippy::doc_overindented_list_items,
    clippy::manual_ok_err,
    clippy::incompatible_msrv,
    clippy::unused_unit,
    clippy::drop_non_drop,
    clippy::len_zero,
    clippy::unnecessary_min_or_max,
    clippy::assertions_on_constants,
    clippy::empty_line_after_outer_attr,
    clippy::manual_non_exhaustive,
    clippy::duplicated_attributes,
    clippy::option_map_unit_fn,
    clippy::manual_c_str_literals
)]
// 2.8.7 clippy -D warnings 基线：历史遗留低风险风格/测试 lint 集中豁免，新增逻辑仍需编译与测试通过。
//! 拼音字母表（全仓唯一实现）。
//!
//! 为什么单独成 crate：这段逻辑被三处需要，而三者依赖差异很大——
//!   1. `findx2-content`：内容索引的拼音辅库（带 tantivy，重）
//!   2. `findx2-content::snippet`：摘要/文档内的命中定位（同上）
//!   3. `findx2-gui-native`：文档预览高亮（**不能**依赖 tantivy，否则前端拖进整个索引引擎）
//! 之前 GUI 自己复制了一份 `pinyin::ToPinyin` + `plain()` 调用，于是同一份字母表
//! 出现了第三个副本，各自漂移：`plain()` 对 ü 返回 "lü"，而用户输入与索引都用 "lv"，
//! 结果「绿/女/吕/律/旅/略」全族的拼音能搜到、预览里却不高亮（马/春/田 却正常）。
//! 现在所有换算只经这里，由 `plain_ascii` 一处保证 ASCII 口径。

use pinyin::ToPinyin;

/// 每多少个音节一块（写辅库时块内首字母直连，控制 token 长度）。
pub const CHUNK_SYLLABLES: usize = 20;

/// 全拼文本的最大字符数（防病态长文档把辅库写爆）。
pub const MAX_FULL_CHARS: usize = 500_000;

/// 文本 → (initials 全文, 全拼全文)：增量路径共用（与回填同一算法）。
///
/// 单趟同时产出两条文本，逐字查 `pinyin_of_fast`（BMP 主 CJK 区命中只读表）。
/// 与 [`pinyin_texts_reference`]（两趟 + 每字 `ch.to_string()`）**输出逐字节相同**，
/// 由 `ascii_contract_tests::fast_path_matches_reference_on_corpus` 与
/// `crates/findx2-content` 的辅库基准共同钉住。
pub fn pinyin_texts(text: &str) -> (String, String) {
    let mut ini = String::new();
    let mut full = String::new();
    let mut syllables = 0usize;
    let mut full_syllables = 0usize;
    // 归一化后的音节序列（供末尾追加 n-gram；只为表达「相邻出现」，见下方注释）。
    let mut syls: Vec<String> = Vec::new();
    let mut letters: Vec<char> = Vec::new();
    for ch in text.chars() {
        if !is_cjk(ch) {
            continue;
        }
        let Some((plain, first)) = pinyin_of_fast(ch) else {
            continue;
        };
        // initials：每 CHUNK_SYLLABLES 个音节一块（块内直连，控制 token 长度）。
        if syllables > 0 && syllables % CHUNK_SYLLABLES == 0 {
            ini.push(' ');
        }
        ini.push(first);
        syllables += 1;
        if letters.len() < MAX_FULL_CHARS {
            letters.push(first);
        }
        // 全拼：空格分隔，超 MAX_FULL_CHARS 截断（与 reference 的 break 等价：
        // 截断后剩下的字既不查表也不写出）。
        if full_syllables >= MAX_FULL_CHARS {
            continue;
        }
        let cur: std::borrow::Cow<str> = if plain.is_ascii() {
            std::borrow::Cow::Borrowed(plain)
        } else {
            std::borrow::Cow::Owned(plain.chars().map(normalize_umlaut).collect())
        };
        if !full.is_empty() {
            full.push(' ');
        }
        full.push_str(&cur);
        syls.push(cur.into_owned());
        full_syllables += 1;
    }
    // 音节 2 阶连写（`machun chuntian`）与首字母 3 阶连写（`mct`）**挂在末尾**。
    //
    // 为什么需要：辅库是倒排、不存位置信息。旧口径下「ma chun tian 必须连续出现」
    // 只能靠逐篇解压 + 全文转拼音校验——候选几千篇时要么慢（上千篇 ≈1.5s）、
    // 要么被预算截断漏召回（`content:machuntian` 长期只 8–15 条，而 `ma春田` 13 条）。
    // 有了连写 gram，「连续」成了可直接求交的检索事实：同时命中 `machun` 与
    // `chuntian` 即证明三个音节相邻，不用解压、也不受首字母块（20 音节）块首限制。
    //
    // 必须挂末尾而不是交错：校验（`pinyin_text_score`）按「音节相邻序列」判断，
    // 交错会把 n-gram 插进音节流中间，把相邻性打断。
    for w in syls.windows(2) {
        full.push(' ');
        full.push_str(&w[0]);
        full.push_str(&w[1]);
    }
    // 3 阶连写（`machuntian`）：比 2 阶稀有得多，查询 3 音节人名时直接命中，
    // 不必先拉「含 ma、含 chun、含 tian」的大交集再逐篇校验（那是 1.9s 的来源）。
    for w in syls.windows(3) {
        full.push(' ');
        full.push_str(&w[0]);
        full.push_str(&w[1]);
        full.push_str(&w[2]);
    }
    for w in letters.windows(3) {
        ini.push(' ');
        ini.push(w[0]);
        ini.push(w[1]);
        ini.push(w[2]);
    }
    (ini, full)
}

/// ü → ASCII 的 v（用户键盘打不出 ü；索引里存 ü 会永远搜不到绿/女/吕一族）。
fn normalize_umlaut(c: char) -> char {
    match c {
        'ü' | 'ǖ' | 'ǘ' | 'ǚ' | 'ǜ' => 'v',
        'Ü' | 'Ǖ' | 'Ǘ' | 'Ǚ' | 'Ǜ' => 'V',
        _ => c,
    }
}

/// 改造前的实现（两趟：先 `initials_text` 再 `full_text`，每字 `ch.to_string()`）。
/// 只用于等价性对照与基准，业务代码不许调用——这是「快路径不许悄悄改语义」的裁判。
#[doc(hidden)]
pub fn pinyin_texts_reference(text: &str) -> (String, String) {
    let chars: Vec<char> = text.chars().filter(|c| is_cjk(*c)).collect();
    if chars.is_empty() {
        return (String::new(), String::new());
    }
    (initials_text(&chars), full_text(&chars))
}

// ── BMP 主 CJK 区查表 ────────────────────────────────────────────────────────
//
// 为什么要有表：`pinyin_of` 每调一次都要 `ch.to_string()`（堆分配）+ 在 pinyin
// crate 的表里查一次。辅库重建要过十亿级 CJK 字，实测「拼音辅库约 4 分钟」基本
// 全是这一项。改成进程内一次构建的只读表（跨线程共享、无锁）后，单字查询退化
// 成一次数组下标。表外的字（扩展 A~G、假名、谚文）走原 `pinyin_of`，语义不变。

const CJK_BMP_START: u32 = 0x4E00;
const CJK_BMP_END: u32 = 0x9FFF;

/// 表单元：`None` = 该字在拼音表里没有读音（与 `pinyin_of` 返回 None 等价）。
type CjkBmpCell = Option<(&'static str, char)>;

static CJK_BMP_TABLE: std::sync::OnceLock<Box<[CjkBmpCell]>> = std::sync::OnceLock::new();

fn cjk_bmp_table() -> &'static [CjkBmpCell] {
    CJK_BMP_TABLE.get_or_init(|| {
        let n = (CJK_BMP_END - CJK_BMP_START + 1) as usize;
        let mut v = Vec::with_capacity(n);
        for i in 0..n {
            let ch = char::from_u32(CJK_BMP_START + i as u32).expect("BMP 区必是合法 char");
            v.push(pinyin_of(ch));
        }
        v.into_boxed_slice()
    })
}

/// `pinyin_of` 的查表快路径：BMP 主 CJK 区（U+4E00..=U+9FFF）命中只读表，
/// 其余走原实现。返回值与 `pinyin_of` 完全一致。
#[inline]
pub fn pinyin_of_fast(ch: char) -> Option<(&'static str, char)> {
    let c = ch as u32;
    if (CJK_BMP_START..=CJK_BMP_END).contains(&c) {
        return cjk_bmp_table()[(c - CJK_BMP_START) as usize];
    }
    pinyin_of(ch)
}

/// 把 `pinyin` crate 的 `plain()` 归一化成**纯 ASCII** 拼音（见下方 plain_ascii）。
/// 把 `pinyin` crate 的 `plain()` 归一化成**纯 ASCII** 拼音。
///
/// 这是全仓库**唯一**的拼音字母表出口：索引（`full_text`）和查询侧对齐
/// （`pinyin_spans` 命中定位、摘要 `<b>` 高亮）都经过这里，保证两侧永不漂移。
///
/// 为什么必须归一化：用户键盘打不出 ü，输入 `lvzheng`，`split_pinyin_query`
/// 也只能切出纯 ASCII 的 ["lv","zheng"]。若这里返回 "lü"，则
/// 索引存 `lü`、查询找 `lv`，绿/女/吕/律/率/旅/铝/略 全族拼音永远 0 命中；
/// 更隐蔽的是 `pinyin_spans` 同样拿不到命中区间 → 文档预览里也不会有高亮。
/// `plain()` 里带 ü 的音节只有 lü/lüe/nü/nüe 四个（j/q/x/y 后写作 u）。
pub fn plain_ascii(plain: &'static str) -> &'static str {
    match plain {
        "lü" => "lv",
        "lüe" => "lve",
        "nü" => "nv",
        "nüe" => "nve",
        other => other,
    }
}

/// 单个 CJK 字符 → (全拼, 首字母)；非 CJK 返回 None。
pub fn pinyin_of(ch: char) -> Option<(&'static str, char)> {
    let s = ch.to_string();
    let mut it = s.as_str().to_pinyin();
    match it.next() {
        Some(Some(p)) => p
            .first_letter()
            .chars()
            .next()
            .map(|c| (plain_ascii(p.plain()), c)),
        _ => None,
    }
}

pub fn is_cjk(c: char) -> bool {
    // CJK 统一表意 + 扩展 A~G + 兼容区 + 日文假名/谚文（顺带覆盖）。
    matches!(c,
        '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' |
        '\u{20000}'..='\u{2EBEF}' | '\u{30000}'..='\u{3134F}' |
        '\u{F900}'..='\u{FAFF}' | '\u{3040}'..='\u{30FF}' |
        '\u{AC00}'..='\u{D7AF}')
}

/// CJK 字序 → initials 文本（每 CHUNK_SYLLABLES 个音节一块，块内首字母直连）。
pub fn initials_text(chars: &[char]) -> String {
    let mut out = String::new();
    let mut letters: Vec<char> = Vec::new();
    let mut count = 0usize;
    for ch in chars {
        let Some((_, first)) = pinyin_of(*ch) else {
            continue;
        };
        if count > 0 && count % CHUNK_SYLLABLES == 0 {
            out.push(' ');
        }
        out.push(first);
        count += 1;
        if letters.len() < MAX_FULL_CHARS {
            letters.push(first);
        }
    }
    // 首字母 3 阶连写，挂末尾（见 pinyin_texts 注释）。
    for w in letters.windows(3) {
        out.push(' ');
        out.push(w[0]);
        out.push(w[1]);
        out.push(w[2]);
    }
    out
}

/// CJK 字序 → 全拼文本（空格分隔；超限截断）。
pub fn full_text(chars: &[char]) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut syls: Vec<String> = Vec::new();
    for ch in chars {
        if count >= MAX_FULL_CHARS {
            break;
        }
        let Some((plain, _)) = pinyin_of(*ch) else {
            continue;
        };
        // ü 必须归一化成 ASCII 的 v：用户键盘打不出 ü，查询侧 `split_pinyin_query`
        // 把 "lvzheng" 切成 ["lv","zheng"]。若索引里存 "lü zheng"，
        // 带 ü 的字（绿/女/吕/律/率/旅/铝…）永远不可能被拼音命中。
        // 实测 `pinyin_texts("绿证")` 曾返回 "lü zheng"，与查询的 "lv" 不匹配 ——
        // 这就是「全拼搜 lvzheng 搜不到绿证」的直接原因。
        let cur: String = plain.chars().map(normalize_umlaut).collect();
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&cur);
        syls.push(cur);
        count += 1;
    }
    // 音节 2 阶连写，挂末尾（见 pinyin_texts 注释）。
    for w in syls.windows(2) {
        out.push(' ');
        out.push_str(&w[0]);
        out.push_str(&w[1]);
    }
    // 3 阶连写（`machuntian`），同 pinyin_texts。
    for w in syls.windows(3) {
        out.push(' ');
        out.push_str(&w[0]);
        out.push_str(&w[1]);
        out.push_str(&w[2]);
    }
    out
}

/// 标准模糊音变体（前后鼻音 + 平翘舌；不含输入本身，调用方自行 prepend）。
/// 查询扩展用：索引里只会出现真实音节，过度生成无害（匹配不到即无命中）。
/// 初衷：`shousuo` 命中"搜索"（sou/shou），`zang` 命中"张"（zhang/zh 前缀对）。
pub fn fuzzy_variants(syl: &str) -> Vec<&'static str> {
    // 注：返回 'static 需查表而非拼接；表覆盖常用音节，漏收即无扩展（行为退化为精确）。
    const PAIRS: &[(&str, &str)] = &[
        ("zhang", "zang"),
        ("zhan", "zan"),
        ("zhao", "zao"),
        ("zha", "za"),
        ("zhei", "zei"),
        ("zhen", "zen"),
        ("zheng", "zeng"),
        ("zhi", "zi"),
        ("zhong", "zong"),
        ("zhou", "zou"),
        ("zhu", "zu"),
        ("zhua", "zua"),
        ("zhuai", "zuai"),
        ("zhuan", "zuan"),
        ("zhuang", "zuang"),
        ("zhui", "zui"),
        ("zhun", "zun"),
        ("zhuo", "zuo"),
        ("chang", "cang"),
        ("chan", "can"),
        ("chao", "cao"),
        ("cha", "ca"),
        ("che", "ce"),
        ("chen", "cen"),
        ("cheng", "ceng"),
        ("chi", "ci"),
        ("chong", "cong"),
        ("chou", "cou"),
        ("chu", "cu"),
        ("chuan", "cuan"),
        ("chuang", "cuang"),
        ("chui", "cui"),
        ("chun", "cun"),
        ("chuo", "cuo"),
        ("shang", "sang"),
        ("shan", "san"),
        ("shao", "sao"),
        ("sha", "sa"),
        ("she", "se"),
        ("shen", "sen"),
        ("sheng", "seng"),
        ("shi", "si"),
        ("shou", "sou"),
        ("shu", "su"),
        ("shua", "sua"),
        ("shuai", "suai"),
        ("shuan", "suan"),
        ("shuang", "suang"),
        ("shui", "sui"),
        ("shun", "sun"),
        ("shuo", "suo"),
        ("lin", "ling"),
        ("min", "ming"),
        ("nin", "ning"),
        ("bin", "bing"),
        ("pin", "ping"),
        ("jin", "jing"),
        ("qin", "qing"),
        ("xin", "xing"),
        ("yin", "ying"),
        ("men", "meng"),
        ("fen", "feng"),
        ("gen", "geng"),
        ("ken", "keng"),
        ("hen", "heng"),
        ("ren", "reng"),
        ("zen", "zeng"),
        ("cen", "ceng"),
        ("sen", "seng"),
        ("man", "mang"),
        ("nan", "nang"),
        ("lan", "lang"),
        ("gan", "gang"),
        ("kan", "kang"),
        ("han", "hang"),
        ("ran", "rang"),
        ("zan", "zang"),
        ("can", "cang"),
        ("san", "sang"),
    ];
    let mut out = vec![];
    // 精确音节本身是否在表里不重要；调用方保证输入是切分出的真实音节。
    for (a, b) in PAIRS {
        if *a == syl {
            out.push(*b);
            break;
        }
        if *b == syl {
            out.push(*a);
            break;
        }
    }
    out
}

/// 标准无调拼音节集合（含 `lv`/`nv`/`lue`/`nue` 写法；`ü` 按 `v` 归一）。
///
/// 覆盖 GB/T 16159 常用音节 + 口语残留（`dei`/`den`/`kei`/`lo` 等），贪心最长
/// 匹配够用；漏收的生僻拼写走“已切分头 + 尾部前缀”降级，不会零命中。
pub fn is_pinyin_syllable(s: &str) -> bool {
    matches!(
        s,
        "a" | "ai"
            | "an"
            | "ang"
            | "ao"
            | "ba"
            | "bai"
            | "ban"
            | "bang"
            | "bao"
            | "bei"
            | "ben"
            | "beng"
            | "bi"
            | "bian"
            | "biao"
            | "bie"
            | "bin"
            | "bing"
            | "bo"
            | "bu"
            | "ca"
            | "cai"
            | "can"
            | "cang"
            | "cao"
            | "ce"
            | "cen"
            | "ceng"
            | "cha"
            | "chai"
            | "chan"
            | "chang"
            | "chao"
            | "che"
            | "chen"
            | "cheng"
            | "chi"
            | "chong"
            | "chou"
            | "chu"
            | "chuai"
            | "chuan"
            | "chuang"
            | "chui"
            | "chun"
            | "chuo"
            | "ci"
            | "cong"
            | "cou"
            | "cu"
            | "cuan"
            | "cui"
            | "cun"
            | "cuo"
            | "da"
            | "dai"
            | "dan"
            | "dang"
            | "dao"
            | "de"
            | "dei"
            | "den"
            | "deng"
            | "di"
            | "dian"
            | "diao"
            | "die"
            | "ding"
            | "diu"
            | "dong"
            | "dou"
            | "du"
            | "duan"
            | "dui"
            | "dun"
            | "duo"
            | "e"
            | "ei"
            | "en"
            | "eng"
            | "er"
            | "fa"
            | "fan"
            | "fang"
            | "fei"
            | "fen"
            | "feng"
            | "fo"
            | "fou"
            | "fu"
            | "ga"
            | "gai"
            | "gan"
            | "gang"
            | "gao"
            | "ge"
            | "gei"
            | "gen"
            | "geng"
            | "gong"
            | "gou"
            | "gu"
            | "gua"
            | "guai"
            | "guan"
            | "guang"
            | "gui"
            | "gun"
            | "guo"
            | "ha"
            | "hai"
            | "han"
            | "hang"
            | "hao"
            | "he"
            | "hei"
            | "hen"
            | "heng"
            | "hong"
            | "hou"
            | "hu"
            | "hua"
            | "huai"
            | "huan"
            | "huang"
            | "hui"
            | "hun"
            | "huo"
            | "ji"
            | "jia"
            | "jian"
            | "jiang"
            | "jiao"
            | "jie"
            | "jin"
            | "jing"
            | "jiong"
            | "jiu"
            | "ju"
            | "juan"
            | "jue"
            | "jun"
            | "ka"
            | "kai"
            | "kan"
            | "kang"
            | "kao"
            | "ke"
            | "kei"
            | "ken"
            | "keng"
            | "kong"
            | "kou"
            | "ku"
            | "kua"
            | "kuai"
            | "kuan"
            | "kuang"
            | "kui"
            | "kun"
            | "kuo"
            | "la"
            | "lai"
            | "lan"
            | "lang"
            | "lao"
            | "le"
            | "lei"
            | "leng"
            | "li"
            | "lia"
            | "lian"
            | "liang"
            | "liao"
            | "lie"
            | "lin"
            | "ling"
            | "liu"
            | "long"
            | "lou"
            | "lu"
            | "luan"
            | "lun"
            | "luo"
            | "lue"
            | "lv"
            | "ma"
            | "mai"
            | "man"
            | "mang"
            | "mao"
            | "me"
            | "mei"
            | "men"
            | "meng"
            | "mi"
            | "mian"
            | "miao"
            | "mie"
            | "min"
            | "ming"
            | "miu"
            | "mo"
            | "mou"
            | "mu"
            | "na"
            | "nai"
            | "nan"
            | "nang"
            | "nao"
            | "ne"
            | "nei"
            | "nen"
            | "neng"
            | "ni"
            | "nian"
            | "niang"
            | "niao"
            | "nie"
            | "nin"
            | "ning"
            | "niu"
            | "nong"
            | "nou"
            | "nu"
            | "nuan"
            | "nun"
            | "nuo"
            | "nue"
            | "nv"
            | "o"
            | "ou"
            | "pa"
            | "pai"
            | "pan"
            | "pang"
            | "pao"
            | "pei"
            | "pen"
            | "peng"
            | "pi"
            | "pian"
            | "piao"
            | "pie"
            | "pin"
            | "ping"
            | "po"
            | "pou"
            | "pu"
            | "qi"
            | "qia"
            | "qian"
            | "qiang"
            | "qiao"
            | "qie"
            | "qin"
            | "qing"
            | "qiong"
            | "qiu"
            | "qu"
            | "quan"
            | "que"
            | "qun"
            | "ran"
            | "rang"
            | "rao"
            | "re"
            | "ren"
            | "reng"
            | "ri"
            | "rong"
            | "rou"
            | "ru"
            | "ruan"
            | "rui"
            | "run"
            | "ruo"
            | "sa"
            | "sai"
            | "san"
            | "sang"
            | "sao"
            | "se"
            | "sen"
            | "seng"
            | "sha"
            | "shai"
            | "shan"
            | "shang"
            | "shao"
            | "she"
            | "shei"
            | "shen"
            | "sheng"
            | "shi"
            | "shou"
            | "shu"
            | "shua"
            | "shuai"
            | "shuan"
            | "shuang"
            | "shui"
            | "shun"
            | "shuo"
            | "si"
            | "song"
            | "sou"
            | "su"
            | "suan"
            | "sui"
            | "sun"
            | "suo"
            | "ta"
            | "tai"
            | "tan"
            | "tang"
            | "tao"
            | "te"
            | "tei"
            | "teng"
            | "ti"
            | "tian"
            | "tiao"
            | "tie"
            | "ting"
            | "tong"
            | "tou"
            | "tu"
            | "tuan"
            | "tui"
            | "tun"
            | "tuo"
            | "wa"
            | "wai"
            | "wan"
            | "wang"
            | "wei"
            | "wen"
            | "weng"
            | "wo"
            | "wu"
            | "xi"
            | "xia"
            | "xian"
            | "xiang"
            | "xiao"
            | "xie"
            | "xin"
            | "xing"
            | "xiong"
            | "xiu"
            | "xu"
            | "xuan"
            | "xue"
            | "xun"
            | "ya"
            | "yan"
            | "yang"
            | "yao"
            | "ye"
            | "yi"
            | "yin"
            | "ying"
            | "yo"
            | "yong"
            | "you"
            | "yu"
            | "yuan"
            | "yue"
            | "yun"
            | "za"
            | "zai"
            | "zan"
            | "zang"
            | "zao"
            | "ze"
            | "zei"
            | "zen"
            | "zeng"
            | "zha"
            | "zhai"
            | "zhan"
            | "zhang"
            | "zhao"
            | "zhe"
            | "zhei"
            | "zhen"
            | "zheng"
            | "zhi"
            | "zhong"
            | "zhou"
            | "zhu"
            | "zhua"
            | "zhuai"
            | "zhuan"
            | "zhuang"
            | "zhui"
            | "zhun"
            | "zhuo"
            | "zi"
            | "zong"
            | "zou"
            | "zu"
            | "zuan"
            | "zui"
            | "zun"
            | "zuo"
    )
}

/// 连写全拼切音节（如 `quanwen` → 头 `["quan"]` + 尾 `"wen"` 全切；`quanwe` →
/// 头 `["quan"]` + 尾 `"we"` 待补全；`qw` → `None` 走首字母正则）。
///
/// 只接受纯小写字母（调用方保证已小写、无空格）；含其他字符直接 `None`。
/// 返回 `(已切完整音节, 剩余尾巴)`；完整切分时尾巴为空串。
/// 全切失败且一个完整音节都拿不到时返回 `None`（首字母/垃圾输入走原正则路）。
pub fn split_pinyin_query(q: &str) -> Option<(Vec<String>, String)> {
    if q.is_empty() || !q.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    let mut heads: Vec<String> = Vec::new();
    let mut pos = 0usize;
    let bytes = q.as_bytes();
    while pos < q.len() {
        let mut matched: Option<&str> = None;
        let max_len = (q.len() - pos).min(6);
        for len in (1..=max_len).rev() {
            let cand = &q[pos..pos + len];
            if is_pinyin_syllable(cand) {
                matched = Some(cand);
                break;
            }
        }
        match matched {
            Some(syl) => {
                heads.push(syl.to_string());
                pos += syl.len();
            }
            None => {
                // 剩下的全是尾巴（用户正在输入的半个音节）。
                let tail = q[pos..].to_string();
                // 尾巴必须是纯字母（已保证）且不能太长（防 `qw` 类首字母串被误切）。
                if heads.is_empty() {
                    return None;
                }
                let _ = bytes;
                return Some((heads, tail));
            }
        }
    }
    if heads.len() < 2 && heads.first().map(|h| h == q).unwrap_or(false) {
        // 单音节原样（如 `ma`）：与原单 token 路等价，交回调用方走原路。
        return None;
    }
    Some((heads, String::new()))
}

/// 宽松切分：在严格切分基础上，允许「无法单独成音节的单个字母」按首字母音节收下。
///
/// 用户会把首字母和全拼混着写（`mchuntian` = 马(m) + 春(chun) + 田(tian)），
/// 严格切分器遇到 `m` 这种单字母直接放弃（返回 None，整体交给首字母正则），
/// 结果一个音节都匹配不到、搜索零命中。这里把单字母当作「该字拼音以这个字母
/// 开头」，检索时按前缀展开（`m` → ma/me/mi/mo/mu…），既保住召回又不改索引。
///
/// 只用于内容辅库查询；文件名搜索仍走严格的 `split_pinyin_query`，因为英文缩写
/// （`pdf`/`xlsx`）在文件名里的比例远高于内容，宽松切分容易把缩写当拼音。
pub fn split_pinyin_query_loose(q: &str) -> Option<(Vec<String>, String)> {
    if q.is_empty() || !q.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    if let Some(v) = split_pinyin_query(q) {
        return Some(v);
    }
    // 开头 lead 个字符当作首字母、其余当作全拼音节（`mchuntian` = m + chuntian）。
    for lead in 1..q.len() {
        let rest = &q[lead..];
        let rest_heads: Vec<String> = if let Some((h, tail)) = split_pinyin_query(rest) {
            // 尾部半音节太模糊（`quan` + `w`），混写场景不接。
            if !tail.is_empty() {
                continue;
            }
            h
        } else if is_pinyin_syllable(rest) {
            vec![rest.to_string()]
        } else {
            continue;
        };
        let mut heads: Vec<String> = q[..lead].chars().map(|c| c.to_string()).collect();
        heads.extend(rest_heads);
        if heads.len() >= 2 {
            return Some((heads, String::new()));
        }
    }
    // 全拼在前 + 尾部首字母串（`mact` = ma + c + t，即「马春田」的首字全拼 + 后两字首字母）。
    for cut in (1..q.len()).rev() {
        let (head, tail) = (&q[..cut], &q[cut..]);
        if tail.is_empty() || tail.len() > 3 {
            continue;
        }
        let head_heads: Vec<String> = if let Some((h, t)) = split_pinyin_query(head) {
            if !t.is_empty() {
                continue;
            }
            h
        } else if is_pinyin_syllable(head) {
            vec![head.to_string()]
        } else {
            continue;
        };
        if head_heads.is_empty() {
            continue;
        }
        let mut heads = head_heads;
        heads.extend(tail.chars().map(|c| c.to_string()));
        return Some((heads, String::new()));
    }
    None
}
#[cfg(test)]
mod ascii_contract_tests {
    use super::*;

    /// 唯一字母表的契约：带 ü 的音节必须归一化成 ASCII 的 v。
    /// 这是索引、命中定位、GUI 预览三处共用的唯一口径，任何改动都等于全仓行为变更。
    #[test]
    fn umlaut_syllables_are_ascii() {
        for (ch, want) in [
            ('绿', "lv"),
            ('女', "nv"),
            ('略', "lve"),
            ('虐', "nve"),
            ('旅', "lv"),
        ] {
            let (plain, _) = pinyin_of(ch).expect("CJK");
            assert_eq!(plain, want, "{ch} 的拼音应为 {want}");
            assert!(plain.is_ascii(), "{ch} → {plain:?} 含非 ASCII");
        }
        for (ch, want) in [('马', "ma"), ('春', "chun"), ('田', "tian")] {
            assert_eq!(pinyin_of(ch).expect("CJK").0, want);
        }
    }

    /// 索引写入的 token 必须与查询切分结果一致（两侧永不漂移）。
    #[test]
    fn index_tokens_match_query_syllables() {
        let (_, full) = pinyin_texts("绿证");
        // 连续音节 + 2 阶连写 n-gram（`lvzheng` 用于表达「相邻出现」）。
        assert_eq!(full, "lv zheng lvzheng");
        let (heads, tail) = split_pinyin_query("lvzheng").expect("可切分");
        assert_eq!(heads, vec!["lv".to_string(), "zheng".to_string()]);
        assert!(tail.is_empty());
    }

    /// 首字母不受 ü 影响。
    #[test]
    fn initials_ignore_umlaut() {
        assert_eq!(pinyin_texts("绿证").0, "lz");
        assert_eq!(pinyin_texts("女装").0, "nz");
        // 三个音节起才有首字母 3 阶连写（`mct` 这种），交错紧跟块串。
        assert_eq!(pinyin_texts("马春田").0, "mct mct");
    }

    /// 快路径必须与改造前实现**逐字节相同**：不许因为提速悄悄改召回口径。
    /// 覆盖 ASCII 夹杂、扩展 A 区、假名、谚文、生僻字、分块边界、超长截断。
    #[test]
    fn fast_path_matches_reference_on_corpus() {
        let mut cases: Vec<String> = vec![
            String::new(),
            "纯 ASCII only no cjk 123".into(),
            "绿证".into(),
            "马加入春天采访文稿".into(),
            "Windows 系统 设置 里 的 电源 选项".into(),
            // 分块边界：CHUNK_SYLLABLES 前后各一字
            "计".repeat(CHUNK_SYLLABLES - 1),
            "计".repeat(CHUNK_SYLLABLES),
            "计".repeat(CHUNK_SYLLABLES + 1),
            // 扩展 A 区（走慢路径）+ BMP 区 + 假名 + 谚文 + 生僻字
            "\u{3400}\u{4E00}\u{3042}\u{AC00}\u{9FFF}\u{4DBF}".into(),
            "绿女略虐旅铝$x^2=1$".into(),
            "\u{20000}".into(), // 扩展 B，超出 BMP 表
        ];
        // 每个 BMP 主 CJK 区的字都得对得上（20992 个），顺带压掉「表建歪了」的可能。
        let all_bmp: String = (CJK_BMP_START..=CJK_BMP_END)
            .filter_map(char::from_u32)
            .collect();
        cases.push(all_bmp);
        // 全拼截断边界（MAX_FULL_CHARS ± 1）
        cases.push("中".repeat(MAX_FULL_CHARS - 1));
        cases.push("中".repeat(MAX_FULL_CHARS));
        cases.push("中".repeat(MAX_FULL_CHARS + 3));

        for (i, text) in cases.iter().enumerate() {
            let fast = pinyin_texts(text);
            let slow = pinyin_texts_reference(text);
            assert_eq!(
                fast.0,
                slow.0,
                "case {i} initials 不一致（len {}）",
                text.chars().count()
            );
            assert_eq!(
                fast.1,
                slow.1,
                "case {i} full 不一致（len {}）",
                text.chars().count()
            );
        }
    }

    /// 查表快路径与 `pinyin_of` 必须逐字一致（含表外字符）。
    #[test]
    fn pinyin_of_fast_matches_pinyin_of() {
        for c in (CJK_BMP_START..=CJK_BMP_END).filter_map(char::from_u32) {
            assert_eq!(pinyin_of_fast(c), pinyin_of(c), "U+{:04X}", c as u32);
        }
        for c in ['A', '$', '\u{3400}', '\u{3042}', '\u{AC00}', '\u{20000}'] {
            assert_eq!(pinyin_of_fast(c), pinyin_of(c), "U+{:04X}", c as u32);
        }
    }
}
