use std::borrow::Cow;
use std::cell::RefCell;
use std::sync::LazyLock;

use regex::RegexSet;
use serde::Deserialize;

const MASKED_BOUNDARY: char = '\u{001E}';
const FRAGMENT_LIMIT: usize = 12;

#[derive(Deserialize)]
struct RawRule {
    id: String,
    pattern: String,
}

#[derive(Deserialize)]
struct RawProfanityRules {
    safe_exact: Vec<String>,
    safe_prefixes: Vec<String>,
    safe_stems: Vec<String>,
    latin_safe_exact: Vec<String>,
    latin_safe_prefixes: Vec<String>,
    pi_safe_latin_exact: Vec<String>,
    pi_safe_cyr_prefixes: Vec<String>,
    pi_safe_split_cyr_exact: Vec<String>,
    mat_rules: Vec<RawRule>,
    latin_mat_rules: Vec<RawRule>,
    pi_cyr_rules: Vec<RawRule>,
    pi_latin_rules: Vec<RawRule>,
    masked_mat_rules: Vec<RawRule>,
}

struct CompiledRuleSet {
    ids: Vec<String>,
    regex: RegexSet,
}

impl CompiledRuleSet {
    fn compile(raw: Vec<RawRule>, label: &str) -> Self {
        let mut ids = Vec::with_capacity(raw.len());
        let mut patterns = Vec::with_capacity(raw.len());
        for r in raw {
            ids.push(r.id);
            patterns.push(r.pattern);
        }
        let regex = RegexSet::new(&patterns)
            .unwrap_or_else(|e| panic!("invalid {label} regex set in profanity_rules.toml: {e}"));
        Self { ids, regex }
    }

    fn match_id(&'static self, word: &str) -> Option<&'static str> {
        self.regex
            .matches(word)
            .into_iter()
            .next()
            .and_then(|idx| self.ids.get(idx).map(String::as_str))
    }
}

struct CompiledProfanityRules {
    safe_exact: Vec<String>,
    safe_prefixes: Vec<String>,
    safe_stems: Vec<String>,
    latin_safe_exact: Vec<String>,
    latin_safe_prefixes: Vec<String>,
    pi_safe_latin_exact: Vec<String>,
    pi_safe_cyr_prefixes: Vec<String>,
    pi_safe_split_cyr_exact: Vec<String>,
    mat: CompiledRuleSet,
    latin_mat: CompiledRuleSet,
    pi_cyr: CompiledRuleSet,
    pi_latin: CompiledRuleSet,
    masked_mat: CompiledRuleSet,
}

static RULES: LazyLock<CompiledProfanityRules> = LazyLock::new(|| {
    let raw: RawProfanityRules = toml::from_str(include_str!("profanity_rules.toml"))
        .expect("embedded profanity_rules.toml must be valid TOML");
    CompiledProfanityRules {
        safe_exact: raw.safe_exact,
        safe_prefixes: raw.safe_prefixes,
        safe_stems: raw.safe_stems,
        latin_safe_exact: raw.latin_safe_exact,
        latin_safe_prefixes: raw.latin_safe_prefixes,
        pi_safe_latin_exact: raw.pi_safe_latin_exact,
        pi_safe_cyr_prefixes: raw.pi_safe_cyr_prefixes,
        pi_safe_split_cyr_exact: raw.pi_safe_split_cyr_exact,
        mat: CompiledRuleSet::compile(raw.mat_rules, "mat_rules"),
        latin_mat: CompiledRuleSet::compile(raw.latin_mat_rules, "latin_mat_rules"),
        pi_cyr: CompiledRuleSet::compile(raw.pi_cyr_rules, "pi_cyr_rules"),
        pi_latin: CompiledRuleSet::compile(raw.pi_latin_rules, "pi_latin_rules"),
        masked_mat: CompiledRuleSet::compile(raw.masked_mat_rules, "masked_mat_rules"),
    }
});

thread_local! {
    static SCRATCH: RefCell<ProfanityScratch> = RefCell::default();
}

#[derive(Default)]
struct ProfanityScratch {
    masked: Vec<u8>,
    stripped: String,
    fragments: FragmentRun,
    candidate: CandidateScratch,
}

#[derive(Default)]
struct CandidateScratch {
    lowered: String,
    mapped: String,
    collapsed1: String,
    collapsed2: String,
}

/// Force-compile embedded profanity rules at startup so malformed TOML fails fast on boot.
pub fn warmup() {
    let _ = &*RULES;
}

/// Maximum swear words credited per single message to prevent spam-farming the leaderboard.
pub const MAX_SWEARS_PER_MESSAGE: u32 = 10;

/// Result of a single-pass profanity scan over a message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProfanityAnalysis {
    /// Number of profanity occurrences detected (capped at [`MAX_SWEARS_PER_MESSAGE`]).
    pub count: u32,
    /// First matched rule ID (used for observability / nofuck violation diagnostics).
    pub first_rule: Option<&'static str>,
}

/// Detect Russian profanity, ignoring the supplied UTF-8 byte ranges for Telegram entities.
pub fn contains_profanity(text: &str, skip_byte_ranges: &[(usize, usize)]) -> bool {
    detect_profanity(text, skip_byte_ranges).is_some()
}

/// Count Russian profanity occurrences in `text` (capped at [`MAX_SWEARS_PER_MESSAGE`]),
/// ignoring the supplied UTF-8 byte ranges for Telegram entities.
pub fn count_profanity(text: &str, skip_byte_ranges: &[(usize, usize)]) -> u32 {
    analyze_profanity(text, skip_byte_ranges).count
}

/// Single-pass profanity analysis returning both the capped count and the first matched rule ID.
pub fn analyze_profanity(text: &str, skip_byte_ranges: &[(usize, usize)]) -> ProfanityAnalysis {
    SCRATCH.with_borrow_mut(|scratch| {
        let cleaned = mask_skipped_ranges(text, skip_byte_ranges, &mut scratch.masked);
        let stripped = strip_invisible_and_combining(&cleaned, &mut scratch.stripped);
        let run = &mut scratch.fragments;
        let candidate = &mut scratch.candidate;

        let mut analysis = ProfanityAnalysis::default();
        run.clear();
        for segment in stripped.split(MASKED_BOUNDARY) {
            let mut prev_was_pi = false;
            for raw in segment
                .split(|c: char| c.is_whitespace() || c == '\u{2800}')
                .filter(|s| !s.is_empty())
            {
                if analysis.count >= MAX_SWEARS_PER_MESSAGE {
                    return analysis;
                }
                if is_url_or_mention(raw) {
                    prev_was_pi = false;
                    run.clear();
                    continue;
                }

                if prev_was_pi && let Some(rule_id) = check_pi_tail(raw, candidate, true) {
                    analysis.count = (analysis.count + 1).min(MAX_SWEARS_PER_MESSAGE);
                    analysis.first_rule.get_or_insert(rule_id);
                    prev_was_pi = false;
                    run.clear();
                    continue;
                }
                prev_was_pi = is_standalone_pi_number(raw);

                let (tok_count, tok_rule) = count_token_profanity(raw, candidate);
                if tok_count > 0 {
                    analysis.count = (analysis.count + tok_count).min(MAX_SWEARS_PER_MESSAGE);
                    if let Some(rule_id) = tok_rule {
                        analysis.first_rule.get_or_insert(rule_id);
                    }
                    run.clear();
                    continue;
                }

                let alnum_chars = raw
                    .chars()
                    .map(fold_fancy_char)
                    .filter(|c| c.is_alphanumeric())
                    .count();
                if run.accepts(alnum_chars) {
                    if run.frag_count == FRAGMENT_LIMIT {
                        run.drop_first();
                    }
                    run.push(raw, alnum_chars);
                    if let Some(rule_id) = run.match_ending_at_last(candidate) {
                        analysis.count = (analysis.count + 1).min(MAX_SWEARS_PER_MESSAGE);
                        analysis.first_rule.get_or_insert(rule_id);
                        run.clear();
                    }
                } else {
                    run.clear();
                }
            }
            run.clear();
        }
        analysis
    })
}

/// Detect Russian profanity and return the matching rule identifier for diagnostics.
pub fn detect_profanity(text: &str, skip_byte_ranges: &[(usize, usize)]) -> Option<&'static str> {
    SCRATCH.with_borrow_mut(|scratch| {
        let cleaned = mask_skipped_ranges(text, skip_byte_ranges, &mut scratch.masked);
        let stripped = strip_invisible_and_combining(&cleaned, &mut scratch.stripped);
        let run = &mut scratch.fragments;
        let candidate = &mut scratch.candidate;

        run.clear();
        for segment in stripped.split(MASKED_BOUNDARY) {
            let mut prev_was_pi = false;
            for raw in segment
                .split(|c: char| c.is_whitespace() || c == '\u{2800}')
                .filter(|s| !s.is_empty())
            {
                if is_url_or_mention(raw) {
                    prev_was_pi = false;
                    run.clear();
                    continue;
                }

                if prev_was_pi && let Some(rule_id) = check_pi_tail(raw, candidate, true) {
                    return Some(rule_id);
                }
                prev_was_pi = is_standalone_pi_number(raw);

                if let Some(rule_id) = check_token(raw, candidate) {
                    return Some(rule_id);
                }

                let alnum_chars = raw
                    .chars()
                    .map(fold_fancy_char)
                    .filter(|c| c.is_alphanumeric())
                    .count();
                if run.accepts(alnum_chars) {
                    if run.frag_count == FRAGMENT_LIMIT {
                        run.drop_first();
                    }
                    run.push(raw, alnum_chars);
                    if let Some(rule_id) = run.match_ending_at_last(candidate) {
                        return Some(rule_id);
                    }
                } else {
                    run.clear();
                }
            }
            run.clear();
        }
        None
    })
}

#[derive(Default)]
struct FragmentRun {
    frag_buf: String,
    frag_ends: [usize; FRAGMENT_LIMIT],
    frag_lens: [usize; FRAGMENT_LIMIT],
    frag_count: usize,
}

impl FragmentRun {
    fn clear(&mut self) {
        self.frag_buf.clear();
        self.frag_count = 0;
    }

    fn accepts(&self, len: usize) -> bool {
        (1..=3).contains(&len)
            || (len == 4 && self.frag_count > 0 && self.frag_lens[self.frag_count - 1] <= 2)
    }

    fn push(&mut self, raw: &str, len: usize) {
        self.frag_buf.extend(
            raw.chars()
                .map(fold_fancy_char)
                .filter(|&c| is_candidate_char(c)),
        );
        self.frag_ends[self.frag_count] = self.frag_buf.len();
        self.frag_lens[self.frag_count] = len;
        self.frag_count += 1;
    }

    fn drop_first(&mut self) {
        let end = self.frag_ends[0];
        self.frag_buf.drain(..end);
        self.frag_ends.copy_within(1.., 0);
        self.frag_lens.copy_within(1.., 0);
        self.frag_count -= 1;
        for offset in &mut self.frag_ends[..self.frag_count] {
            *offset -= end;
        }
    }

    /// Incrementally checks only new spans ending at the most recently pushed fragment,
    /// avoiding O(k^2) re-checks of already-verified earlier pairs as the window slides.
    fn match_ending_at_last(&self, scratch: &mut CandidateScratch) -> Option<&'static str> {
        if self.frag_count < 2 {
            return None;
        }
        let last = self.frag_count - 1;
        let end = self.frag_ends[last];
        let mut start = 0;
        for i in 0..last {
            let middle = self.frag_ends[i];
            let next_end = self.frag_ends[i + 1];
            let (left_len, next_len) = (self.frag_lens[i], self.frag_lens[i + 1]);
            if last == i + 1 {
                if !(left_len <= 2 || next_len <= 2 || (left_len <= 3 && next_len <= 3)) {
                    start = middle;
                    continue;
                }
                if is_safe_split(&self.frag_buf[start..middle], &self.frag_buf[middle..end]) {
                    start = middle;
                    continue;
                }
            } else if left_len <= 2
                && next_len > 3
                && is_safe_split(
                    &self.frag_buf[start..middle],
                    &self.frag_buf[middle..next_end],
                )
            {
                // Keep following words out of phrases such as «за лупу».
                start = middle;
                continue;
            }
            if let Some(rule_id) = check_candidate(&self.frag_buf[start..end], scratch) {
                return Some(rule_id);
            }
            start = middle;
        }
        None
    }
}

fn is_safe_split(left: &str, right: &str) -> bool {
    let left = left.chars().flat_map(char::to_lowercase);
    let right = right.chars().flat_map(char::to_lowercase);
    (left.clone().eq("за".chars()) && right.clone().take(3).eq("луп".chars()))
        || (left.eq("от".chars()) && right.take(3).eq("теб".chars()))
}

fn mask_skipped_ranges<'a>(
    text: &'a str,
    ranges: &[(usize, usize)],
    bytes: &'a mut Vec<u8>,
) -> Cow<'a, str> {
    if ranges.is_empty() {
        return Cow::Borrowed(text);
    }
    bytes.clear();
    bytes.extend_from_slice(text.as_bytes());
    for &(start, end) in ranges {
        let mut s = start.min(text.len());
        let mut e = end.min(text.len());
        while !text.is_char_boundary(s) {
            s -= 1;
        }
        while !text.is_char_boundary(e) {
            e -= 1;
        }
        if s < e {
            bytes[s..e].fill(b' ');
            bytes[s] = MASKED_BOUNDARY as u8;
        }
    }
    Cow::Borrowed(std::str::from_utf8(bytes).expect("mask preserves UTF-8"))
}

fn is_invisible_or_combining(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}'..='\u{1160}' | '\u{180E}'
        | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}'
        | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFA0}'
        | '\u{E0000}'..='\u{E007F}' | '\u{E0100}'..='\u{E01EF}'
        | '\u{0000}'..='\u{0008}' | '\u{000B}'..='\u{000C}' | '\u{000E}'..='\u{001D}'
        | '\u{001F}' | '\u{007F}' | '\u{0300}'..='\u{036F}' | '\u{0483}'..='\u{0489}'
        | '\u{1AB0}'..='\u{1AFF}' | '\u{1DC0}'..='\u{1DFF}' | '\u{20D0}'..='\u{20FF}'
        | '\u{FE20}'..='\u{FE2F}'
    )
}

fn strip_invisible_and_combining<'a>(s: &'a str, out: &'a mut String) -> Cow<'a, str> {
    if !s
        .bytes()
        .any(|b| b >= 0xC2 || (b.is_ascii_control() && !matches!(b, b'\t' | b'\n' | b'\r' | 0x1E)))
        || !s.chars().any(is_invisible_or_combining)
    {
        return Cow::Borrowed(s);
    }
    out.clear();
    for c in s.chars() {
        if c == '\u{0306}' {
            if out.ends_with('и') {
                out.pop();
                out.push('й');
            } else if out.ends_with('И') {
                out.pop();
                out.push('Й');
            }
        } else if !is_invisible_or_combining(c) {
            out.push(c);
        }
    }
    Cow::Borrowed(out)
}

fn starts_with_ascii_ci(s: &str, prefix: &str) -> bool {
    s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn is_url_or_mention(tok: &str) -> bool {
    let tok = tok.trim_start_matches(['(', '[', '{', '"', '\'', '«']);
    matches!(tok.as_bytes().first(), Some(b'@' | b'/'))
        || ["http://", "https://", "www.", "t.me/"]
            .iter()
            .any(|prefix| starts_with_ascii_ci(tok, prefix))
}

fn fold_fancy_char(c: char) -> char {
    let code = c as u32;
    let folded = match c {
        '\u{FF01}'..='\u{FF5E}' => code - 0xFEE0,
        '\u{24B6}'..='\u{24CF}' => code - 0x24B6 + u32::from('A'),
        '\u{24D0}'..='\u{24E9}' => code - 0x24D0 + u32::from('a'),
        '\u{2460}'..='\u{2468}' => code - 0x2460 + u32::from('1'),
        '\u{24EA}' => u32::from('0'),
        '\u{1F130}'..='\u{1F149}' => code - 0x1F130 + u32::from('A'),
        '\u{1F150}'..='\u{1F169}' => code - 0x1F150 + u32::from('A'),
        '🅰' => return 'a',
        '🅱' => return 'b',
        '🅾' => return 'o',
        '🅿' => return 'p',
        'ℎ' => return 'h',
        'ℓ' => return 'l',
        'ℬ' => return 'b',
        'ℰ' => return 'e',
        'ℱ' => return 'f',
        'ℋ' => return 'h',
        'ℐ' => return 'i',
        'ℛ' => return 'r',
        '\u{1D400}'..='\u{1D6A3}' if c.is_alphabetic() => {
            let offset = (code - 0x1D400) % 52;
            if offset < 26 {
                u32::from('A') + offset
            } else {
                u32::from('a') + offset - 26
            }
        }
        _ => return c,
    };
    char::from_u32(folded).unwrap_or(c)
}

fn is_cyrillic(c: char) -> bool {
    matches!(c, '\u{0400}'..='\u{052F}' | '\u{1C80}'..='\u{1C8F}' | '\u{A640}'..='\u{A69F}')
}

/// Canonical precomposed diacritic folding (UAX #15 subset) for Cyrillic and Latin
/// lookalikes such as iOS long-press vowels, preserving `й` intact and mapping `ё -> е`.
fn fold_diacritic(c: char) -> char {
    match c {
        // Precomposed Cyrillic diacritics (preserving `й`)
        'ӑ' | 'ӓ' | 'ӕ' => 'а',
        'ѐ' | 'ӗ' | 'ё' | 'є' => 'е',
        'ѝ' | 'ӣ' | 'ӥ' | 'і' | 'ї' => 'и',
        'ӧ' | 'ө' | 'ӫ' => 'о',
        'ӯ' | 'ӱ' | 'ӳ' | 'ў' => 'у',
        'ӹ' => 'ы',
        'ӭ' => 'э',
        'җ' | 'ӂ' | 'ӝ' => 'ж',
        'ӟ' => 'з',
        'қ' | 'ҝ' | 'ҡ' | 'ҟ' => 'к',
        'ң' | 'ӈ' => 'н',
        'ҳ' => 'х',
        // Precomposed Latin diacritics
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => 'i',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'ď' | 'đ' => 'd',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'ŕ' | 'ŗ' | 'ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' => 's',
        'ţ' | 'ť' | 'ŧ' => 't',
        'ź' | 'ż' | 'ž' => 'z',
        'ĺ' | 'ļ' | 'ľ' | 'ł' => 'l',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
        'ĥ' | 'ħ' => 'h',
        'ķ' => 'k',
        'ŵ' => 'w',
        _ => c,
    }
}

fn map_latin_leet(c: char) -> char {
    match c {
        '0' => 'o',
        '1' | '!' | '|' => 'i',
        '2' | '3' => 'z',
        '4' | '@' => 'a',
        '5' | '$' => 's',
        '6' | '8' => 'b',
        '7' => 't',
        _ => c,
    }
}

fn map_cyrillic_visual(c: char) -> char {
    match c {
        'R' => 'я',
        'ё' | 'є' | 'e' | 'ε' | '€' => 'е',
        'і' | 'ї' | 'ӏ' | 'ι' | 'i' | 'u' | '1' | '!' | '|' | 'ј' => 'и',
        'ґ' | 'g' | 'r' => 'г',
        'ў' | 'y' | 'υ' => 'у',
        'α' | 'a' | '@' | 'ә' => 'а',
        'o' | '0' | 'ο' | 'ө' => 'о',
        'p' | 'ρ' => 'р',
        'c' | 'ς' | 'ҫ' | 's' | '$' | '5' => 'с',
        'x' | 'χ' | 'ҳ' => 'х',
        'k' | 'κ' | 'қ' => 'к',
        'm' | 'μ' => 'м',
        'h' | 'η' | 'һ' => 'н',
        't' | 'τ' | '7' => 'т',
        'b' | '6' | 'β' => 'б',
        'l' | 'ⅼ' => 'л',
        'n' => 'п',
        'd' => 'д',
        'z' | '2' | '3' | 'ѕ' => 'з',
        'v' | '8' => 'в',
        'w' => 'ш',
        '9' => 'я',
        '4' => 'ч',
        _ => c,
    }
}

fn map_cyrillic_visual_alt(c: char) -> char {
    match c {
        'u' => 'у',
        'y' | 'j' | 'ј' => 'й',
        '4' => 'а',
        '6' => 'д',
        '8' => 'б',
        '$' | 's' | '5' => 'з',
        'b' => 'ь',
        _ => map_cyrillic_visual(c),
    }
}

fn is_standalone_pi_number(raw: &str) -> bool {
    let trimmed = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '.' && c != ',');
    matches!(trimmed, "3.14" | "3,14" | "3.1415" | "3,1415")
}

fn is_safe_pi_cyr_tail(word: &str, split_token: bool) -> bool {
    if RULES
        .pi_safe_cyr_prefixes
        .iter()
        .any(|p| word.starts_with(p.as_str()))
    {
        return true;
    }
    split_token && RULES.pi_safe_split_cyr_exact.iter().any(|s| s == word)
}

fn check_pi_tail(
    raw: &str,
    scratch: &mut CandidateScratch,
    split_token: bool,
) -> Option<&'static str> {
    let trimmed = raw.trim_matches(|c: char| !fold_fancy_char(c).is_alphanumeric());
    if trimmed.len() < 2 {
        return None;
    }
    scratch.lowered.clear();
    for c in trimmed.chars().map(fold_fancy_char) {
        for lc in c.to_lowercase() {
            scratch.lowered.push(fold_diacritic(lc));
        }
    }
    let has_cyr = scratch.lowered.chars().any(is_cyrillic);
    if has_cyr {
        scratch.mapped.clear();
        for c in scratch.lowered.chars() {
            let ch = map_cyrillic_visual(c);
            if is_cyrillic(ch) {
                scratch.mapped.push(ch);
            } else if c.is_alphanumeric() {
                return None;
            }
        }
        return find_variant_rule(
            &scratch.mapped,
            &mut scratch.collapsed1,
            &mut scratch.collapsed2,
            |w| {
                (!is_safe_pi_cyr_tail(w, split_token))
                    .then(|| RULES.pi_cyr.match_id(w))
                    .flatten()
            },
        );
    }
    scratch.mapped.clear();
    for c in scratch.lowered.chars() {
        let ch = map_latin_leet(c);
        if ch.is_ascii_lowercase() {
            scratch.mapped.push(ch);
        } else if c.is_alphanumeric() {
            return None;
        }
    }
    if RULES
        .pi_safe_latin_exact
        .iter()
        .any(|s| s == scratch.mapped.as_str())
    {
        return None;
    }
    find_variant_rule(
        &scratch.mapped,
        &mut scratch.collapsed1,
        &mut scratch.collapsed2,
        |w| RULES.pi_latin.match_id(w),
    )
}

fn check_pi_decimal_prefix(raw: &str, scratch: &mut CandidateScratch) -> Option<&'static str> {
    let trimmed = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '.' && c != ',');
    let pi_idx = trimmed.find("3.14").or_else(|| trimmed.find("3,14"))?;
    let prefix = &trimmed[..pi_idx];
    let after_pi = &trimmed[pi_idx + 4..];
    // Skip optional extra digits of pi (e.g. 3.14159) only when followed by a letter tail.
    let tail = after_pi.trim_start_matches(|c: char| c.is_ascii_digit());
    if tail.len() < 2 || tail.starts_with('.') || tail.starts_with(',') {
        return None;
    }
    if !prefix.is_empty() {
        let tail_has_cyr = tail
            .chars()
            .map(fold_fancy_char)
            .flat_map(char::to_lowercase)
            .map(fold_diacritic)
            .any(is_cyrillic);
        let valid_prefix = if tail_has_cyr {
            let pref_lower: String = prefix
                .chars()
                .map(fold_fancy_char)
                .flat_map(char::to_lowercase)
                .map(fold_diacritic)
                .map(map_cyrillic_visual)
                .collect();
            matches!(
                pref_lower.as_str(),
                "о" | "а"
                    | "об"
                    | "от"
                    | "до"
                    | "за"
                    | "на"
                    | "по"
                    | "при"
                    | "про"
                    | "пере"
                    | "под"
                    | "вы"
                    | "вз"
                    | "раз"
                    | "рас"
                    | "с"
                    | "у"
                    | "не"
                    | "ни"
                    | "в"
            )
        } else {
            let pref_lower: String = prefix
                .chars()
                .map(fold_fancy_char)
                .flat_map(char::to_lowercase)
                .map(fold_diacritic)
                .collect();
            matches!(
                pref_lower.as_str(),
                "o" | "a"
                    | "ob"
                    | "ot"
                    | "do"
                    | "za"
                    | "na"
                    | "po"
                    | "pri"
                    | "pro"
                    | "pere"
                    | "pod"
                    | "vy"
                    | "raz"
                    | "ras"
                    | "s"
                    | "u"
                    | "ne"
                    | "ni"
            )
        };
        if !valid_prefix {
            return None;
        }
    }
    check_pi_tail(tail, scratch, false)
}

fn is_candidate_char(c: char) -> bool {
    c.is_alphanumeric() || is_wildcard(c) || matches!(c, '@' | '!' | '|' | '$' | '€')
}

fn is_wildcard(c: char) -> bool {
    matches!(c, '*' | '#' | '?' | '%')
}

fn is_hex_hash(word: &str) -> bool {
    (7..=64).contains(&word.len())
        && word.bytes().all(|b| b.is_ascii_hexdigit())
        && word.bytes().any(|b| b.is_ascii_digit())
        && word.bytes().any(|b| matches!(b, b'a'..=b'f'))
}

fn safe_latin(word: &str) -> bool {
    RULES.latin_safe_exact.iter().any(|s| s == word)
        || RULES
            .latin_safe_prefixes
            .iter()
            .any(|p| word.starts_with(p.as_str()))
}

fn matches_mat_rule(word: &str, has_cyrillic: bool) -> Option<&'static str> {
    if !has_cyrillic && word == "еб" {
        return None;
    }
    // Common words used as prefixes can be glued directly to a profanity root.
    for prefix in ["веб", "себе", "себя", "хлеб"] {
        if let Some(tail) = word.strip_prefix(prefix)
            && tail != "еб"
            && let Some(rule_id) = RULES.mat.match_id(tail)
        {
            return Some(rule_id);
        }
    }
    if RULES.safe_exact.iter().any(|s| s == word)
        || RULES
            .safe_prefixes
            .iter()
            .any(|p| word.starts_with(p.as_str()))
        || RULES
            .safe_stems
            .iter()
            .any(|stem| word.contains(stem.as_str()))
    {
        return None;
    }
    RULES.mat.match_id(word)
}

fn check_token(raw: &str, scratch: &mut CandidateScratch) -> Option<&'static str> {
    if let Some(rule_id) = check_pi_decimal_prefix(raw, scratch) {
        return Some(rule_id);
    }
    if let Some(rule_id) = check_candidate(raw, scratch) {
        return Some(rule_id);
    }
    for part in raw.split(|c| !is_candidate_char(fold_fancy_char(c))) {
        if part != raw
            && let Some(rule_id) = check_candidate(part, scratch)
        {
            return Some(rule_id);
        }
        for sub in part.split(|c| !fold_fancy_char(c).is_alphanumeric()) {
            if sub != part
                && let Some(rule_id) = check_candidate(sub, scratch)
            {
                return Some(rule_id);
            }
        }
    }
    None
}

fn count_token_profanity(raw: &str, scratch: &mut CandidateScratch) -> (u32, Option<&'static str>) {
    let mut matched = 0_u32;
    let mut first_rule: Option<&'static str> = None;

    for part in raw
        .split(|c| !is_candidate_char(fold_fancy_char(c)))
        .filter(|s| !s.is_empty())
    {
        if let Some(rule_id) = check_candidate(part, scratch) {
            matched += 1;
            first_rule.get_or_insert(rule_id);
            continue;
        }
        for sub in part
            .split(|c| !fold_fancy_char(c).is_alphanumeric())
            .filter(|s| !s.is_empty() && *s != part)
        {
            if let Some(rule_id) = check_candidate(sub, scratch) {
                matched += 1;
                first_rule.get_or_insert(rule_id);
                break;
            }
        }
    }

    if matched > 0 {
        return (matched, first_rule);
    }

    if let Some(rule_id) = check_token(raw, scratch) {
        return (1, Some(rule_id));
    }
    (0, None)
}

fn check_candidate(token: &str, scratch: &mut CandidateScratch) -> Option<&'static str> {
    if token.len() < 2 {
        return None;
    }
    let token = token.trim_matches(|c: char| !fold_fancy_char(c).is_alphanumeric());
    let has_cyrillic = token.chars().any(is_cyrillic);
    let mut has_umlaut_a = false;
    scratch.lowered.clear();
    for c in token.chars().map(fold_fancy_char) {
        if c == 'R' && has_cyrillic {
            scratch.lowered.push(c);
        } else {
            for lc in c.to_lowercase() {
                if matches!(lc, 'ä' | 'ӓ') {
                    has_umlaut_a = true;
                }
                scratch.lowered.push(fold_diacritic(lc));
            }
        }
    }
    let lowered = &scratch.lowered;
    if lowered.len() < 2 {
        return None;
    }

    if !has_cyrillic {
        if is_hex_hash(lowered) {
            return None;
        }
        let has_leet = lowered
            .chars()
            .any(|c| c.is_ascii_digit() || matches!(c, '@' | '!' | '|' | '$'));
        let pure_latin = lowered
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b == b'\'');
        if pure_latin {
            if safe_latin(lowered) {
                return None;
            }
            if let Some(rule_id) = find_variant_rule(
                lowered,
                &mut scratch.collapsed1,
                &mut scratch.collapsed2,
                |word| {
                    (!safe_latin(word))
                        .then(|| RULES.latin_mat.match_id(word))
                        .flatten()
                },
            ) {
                return Some(rule_id);
            }
            // ASCII letters alone need an explicit visual spelling before the Cyrillic pass.
            if !lowered
                .strip_prefix('x')
                .and_then(|tail| tail.strip_suffix('u'))
                .is_some_and(|middle| !middle.is_empty() && middle.bytes().all(|b| b == b'y'))
            {
                return None;
            }
        } else if has_leet && !safe_latin(lowered) {
            // Try Latin leetspeak normalization (e.g., p1zd4, p!zdec, 6lya7, e64t, g0nd0n).
            scratch.mapped.clear();
            let mut all_latin = true;
            for c in lowered.chars() {
                if is_wildcard(c) {
                    all_latin = false;
                    break;
                }
                let ch = map_latin_leet(c);
                if ch.is_ascii_lowercase() || ch == '\'' {
                    scratch.mapped.push(ch);
                } else if c.is_alphanumeric() {
                    all_latin = false;
                    break;
                }
            }
            if all_latin
                && !scratch.mapped.is_empty()
                && !safe_latin(&scratch.mapped)
                && let Some(rule_id) = find_variant_rule(
                    &scratch.mapped,
                    &mut scratch.collapsed1,
                    &mut scratch.collapsed2,
                    |word| {
                        (!safe_latin(word))
                            .then(|| RULES.latin_mat.match_id(word))
                            .flatten()
                    },
                )
            {
                return Some(rule_id);
            }
        }
    }

    let mapped = &mut scratch.mapped;
    let mut wildcard = false;
    let mut letters = 0;
    mapped.clear();
    for c in lowered.chars() {
        if is_wildcard(c) {
            wildcard = true;
            if !mapped.ends_with('*') {
                mapped.push('*');
            }
            continue;
        }
        let ch = map_cyrillic_visual(c);
        if is_cyrillic(ch) {
            letters += 1;
            mapped.push(ch);
        } else if c.is_alphanumeric() {
            return None;
        }
    }
    if wildcard
        && letters >= 2
        && let Some(rule_id) = RULES.masked_mat.match_id(mapped.trim_matches('*'))
    {
        return Some(rule_id);
    }
    mapped.retain(|c| c != '*');
    if let Some(rule_id) = find_variant_rule(
        mapped,
        &mut scratch.collapsed1,
        &mut scratch.collapsed2,
        |word| matches_mat_rule(word, has_cyrillic),
    ) {
        return Some(rule_id);
    }

    // In mixed/Cyrillic tokens with `ä`/`ӓ` (e.g. `блä`, `блäть`), also test `ä -> я`.
    if has_cyrillic && has_umlaut_a {
        mapped.clear();
        for c in token.chars().map(fold_fancy_char) {
            if c == 'R' {
                mapped.push('я');
                continue;
            }
            for lc in c.to_lowercase() {
                let ch = if matches!(lc, 'ä' | 'ӓ') {
                    'я'
                } else {
                    map_cyrillic_visual(fold_diacritic(lc))
                };
                if is_cyrillic(ch) {
                    mapped.push(ch);
                }
            }
        }
        if let Some(rule_id) = find_variant_rule(
            mapped,
            &mut scratch.collapsed1,
            &mut scratch.collapsed2,
            |word| matches_mat_rule(word, true),
        ) {
            return Some(rule_id);
        }
    }

    // Disambiguate ambiguous leet/visual chars individually and together.
    let mut any_ambiguous = false;
    for (from, to) in [
        ('u', 'у'),
        ('y', 'й'),
        ('j', 'й'),
        ('4', 'а'),
        ('6', 'д'),
        ('8', 'б'),
        ('$', 'з'),
        ('s', 'з'),
        ('5', 'з'),
        ('b', 'ь'),
    ] {
        if lowered.contains(from) {
            any_ambiguous = true;
            mapped.clear();
            mapped.extend(
                lowered
                    .chars()
                    .map(|c| {
                        if c == from {
                            to
                        } else {
                            map_cyrillic_visual(c)
                        }
                    })
                    .filter(|&c| is_cyrillic(c)),
            );
            if let Some(rule_id) = find_variant_rule(
                mapped,
                &mut scratch.collapsed1,
                &mut scratch.collapsed2,
                |word| matches_mat_rule(word, has_cyrillic),
            ) {
                return Some(rule_id);
            }
        }
    }
    if any_ambiguous {
        mapped.clear();
        mapped.extend(
            lowered
                .chars()
                .map(map_cyrillic_visual_alt)
                .filter(|&c| is_cyrillic(c)),
        );
        if let Some(rule_id) = find_variant_rule(
            mapped,
            &mut scratch.collapsed1,
            &mut scratch.collapsed2,
            |word| matches_mat_rule(word, has_cyrillic),
        ) {
            return Some(rule_id);
        }
    }
    None
}

fn find_variant_rule(
    word: &str,
    collapsed1: &mut String,
    collapsed2: &mut String,
    matches: impl Fn(&str) -> Option<&'static str>,
) -> Option<&'static str> {
    if let Some(rule_id) = matches(word) {
        return Some(rule_id);
    }
    if !word.as_bytes().windows(2).any(|pair| pair[0] == pair[1]) && word.is_ascii() {
        return None;
    }
    collapsed1.clear();
    collapsed2.clear();
    let mut prev = None;
    let mut repeat = false;
    for c in word.chars() {
        if prev == Some(c) {
            if !repeat {
                collapsed2.push(c);
                repeat = true;
            }
        } else {
            collapsed1.push(c);
            collapsed2.push(c);
            prev = Some(c);
            repeat = false;
        }
    }
    if collapsed1.len() < word.len()
        && let Some(rule_id) = matches(collapsed1)
    {
        return Some(rule_id);
    }
    if collapsed2.len() < word.len() {
        return matches(collapsed2);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_direct_and_obfuscated_russian_mat() {
        assert!(contains_profanity("ну и хуйня", &[]));
        assert!(contains_profanity("бляяяяять что происходит", &[]));
        assert!(contains_profanity("это пиздец полный", &[]));
        assert!(contains_profanity("xуй через латиницу", &[]));
        assert!(contains_profanity("х.у.й через точки", &[]));
        assert!(contains_profanity("б л я т ь по буквам", &[]));
        assert!(contains_profanity("заебало уже", &[]));
        assert!(contains_profanity("отъебись", &[]));
        assert_eq!(detect_profanity("въебать", &[]), Some("mat_eb_v_hard"));
        assert_eq!(detect_profanity("вьебал", &[]), Some("mat_eb_v_hard"));
        assert_eq!(detect_profanity("манда", &[]), Some("mat_manda"));
        assert_eq!(detect_profanity("манду", &[]), Some("mat_manda"));
    }

    #[test]
    fn detects_unicode_visual_leet_masked_and_split_forms() {
        let obfuscated = [
            "х\u{0301}уи\u{0306}",
            "ХУИ\u{0306}",
            "х\u{200B}у\u{202E}й",
            "х\u{2800}у\u{2800}й",
            "х\u{E0100}у\u{E007F}й",
            "ху\u{0483}й",
            "pi\u{0007}zdec",
            "χуй",
            "хўй",
            "пїзда",
            "𝘅уй",
            "ｘуй",
            "ⓧуй",
            "🅱ля",
            "🅇уй",
            "🅧уй",
            "ℰбать",
            "хuй",
            "п!зда",
            "п|зда",
            "пи$да",
            "пиsда",
            "еб4ть",
            "блRть",
            "6ля",
            "бля!",
            "х*й",
            "бл*ть",
            "п*здец",
            "еб*ть",
            "х##й",
            "бл%ть",
            "п?здец",
            "pizdec",
            "blyat",
            "nahuy",
            "nahui",
            "pohui",
            "khui",
            "zaebal",
            "pidor",
            "xyu",
            "xyyyu",
            "6lya",
            "n1zda",
            "e6at",
            "ebat",
            "ebati",
            "ху й",
            "х уй",
            "бл я",
            "бл ять",
            "пи здец",
            "га ндон",
            "му дак",
            "шл юха",
            "за лу па",
            "за луп а",
            "б л я т ь",
            "0 0 0 0 0 0 0 0 0 0 0 0 0 пи здец",
            "вебхуй",
            "себепизда",
            "хлебхуй",
            "вебху-у-уй",
            "привет,х*й",
            "привет,п!зда",
            "привет!хуй",
            "себяхуй",
            "еб",
            "паxуй",
            "пистец",
            // Issue #24: precomposed & decomposed Cyrillic/Latin diacritics
            "пиздӑ",
            "пиздӓ",
            "ПИЗДӒ!",
            "пизда\u{0306}",
            "пизда\u{0308}",
            "пизда\u{0304}",
            "бля\u{0301}",
            "блä",
            "блäть",
            "БЛÄТЬ!",
            "пиздä",
            "blyát",
            "pízděc",
            "náhuy",
            "pídor",
            // Issue #24: mixed letters & full leetspeak digits
            "бlя",
            "бlять",
            "шlюха",
            "заlупа",
            "хуy",
            "хuy",
            "нахуy",
            "пиз6а",
            "пиз6ец",
            "p1zd4",
            "n1zd4",
            "p!zdec",
            "e64t",
            "e8at",
            "6lya7",
            "бля7ь",
            "е8ать",
            "8ля",
            "пи2дец",
            "пи5дец",
            "ебу4ий",
            "g0nd0n",
            "3alupa",
            "xuy",
            "xui",
            "xyi",
            "blja",
            "bljat",
            "zaeb",
            "ebnut",
            "huli",
            "khuli",
            "pidr",
            "pidrila",
            "shluha",
            // Issue #24: 3.14 decimal prefix replacing "пи"
            "3.14зда",
            "3.14здец",
            "3.14дор",
            "3.14дарас",
            "3.14даром",
            "3.14дрила",
            "3,14зда",
            "3.1415здец",
            "о3.14зденеть",
            "3.14 здец",
            "3.14 зда",
            "3.14 дор",
            "3.14 стец",
            "3.14zda",
            "3.14zdec",
            "3.14dor",
        ];
        for s in obfuscated {
            assert!(contains_profanity(s, &[]), "missed {s:?}");
        }
    }

    #[test]
    fn avoids_false_positives_on_innocent_russian_words() {
        let safe_sentences = [
            "Нельзя оскорблять участников чата",
            "Мы употребляем хороший кофе",
            "Корабль плывет, стебель гнется, ансамбль играет",
            "Нужно застраховать автомобиль и подстраховаться",
            "Команда получила мандат и купила хлеб ребенку",
            "Скипидар, таблица, публикация, рубль, дубликат",
            "Вебсаня написал код на Rust и провел вебинар",
            "Психолог, хутор, художник, хурма, бляха, блямба",
            "https://example.com/pizda-test-url @pizdec_bot",
            "страх уйди пожалуйста",
            "страх\u{2800}уйди",
            "за лупу, за лупой, ЗА ЛУПУ",
            "за лупу и линзу",
            "в Ебурге",
            "из Ебурга",
            "hui",
            "huilometer",
            "ebeshow",
            "ebay ebpf ebola ebony debian debug debate debut disable enable",
            "rebased reboot table public publish push build proxy script hub github hello hyper",
            "byte ruby python hue web pebble bubble stub sub club pub cup hubs hu",
            "себе себя тебе наиболее блеять екатеринбург велосипед логопед педиатр",
            "от тебя",
            "ОТ ТЕБЯ",
            "себе-то",
            "себя-то",
            "себялюбие",
            "мандат мандарин скипидар художник хутор хурма бляха",
            "🇽🇾🇺",
            "по*иск",
            "х https://example.com у й",
            "х @user у й",
            "х /command у й",
            "х \u{001E} у й",
            "х . у й",
            // Issue #24 negative corpus: decimals, versions, tech tokens, foreign diacritics, URLs/mentions
            "3.14",
            "3.14159",
            "3,14",
            "3.14м",
            "3.14 кг",
            "3.14 метра и 3,14 рубля",
            "3.14 здесь",
            "3.14 здания",
            "3.14 здоровый",
            "3.14 сдал",
            "3.14 сделал",
            "3.14 дороже",
            "3.14 друга",
            "3.14 дерева",
            "3.14 даром",
            "3.14 door",
            "3.14 drop",
            "3.14 dark",
            "v3.14drop",
            "v3.14.2",
            "Python 3.14.0 релиз",
            "1.1.0 2026-12-13 1080p 4k 64bit",
            "base64 sha256 h264 x86_64 utf8 ipv4 ipv6 mp4 k8s i18n l10n b2b 7zip",
            "Märchen Ärger über café naïve résumé Müller José Björk",
            "https://3.14zda.example/path @3.14dor_bot",
            "hulu",
            // v1.2.1 live regression & audit false positives (individual words + full phrase)
            "Себастьян решил подебатировать про себорею и Хулио",
            "Себастьян",
            "себорея",
            "себорею",
            "Себу",
            "Себряков",
            "подебатировать",
            "подебоширить",
            "Ибатуллин",
            "ибанез",
            "хулить",
            "хулитель",
            "Хулио",
            "Хулия",
            "Хуйчжоу",
            "Huynh",
            "Sebald",
            "Ebates",
            "Ebanks",
            "Ebla",
            "mudlogging",
            "e6a7c0d",
            "4422f27",
            "8c72815",
            "мандала",
        ];
        for s in safe_sentences {
            assert_eq!(
                detect_profanity(s, &[]),
                None,
                "false positive on safe sentence: {s}"
            );
        }
        assert_eq!(RULES.mat.ids.len(), RULES.mat.regex.len());
        assert_eq!(RULES.latin_mat.ids.len(), RULES.latin_mat.regex.len());
        assert_eq!(RULES.pi_cyr.ids.len(), RULES.pi_cyr.regex.len());
        assert_eq!(RULES.pi_latin.ids.len(), RULES.pi_latin.regex.len());
        assert_eq!(RULES.masked_mat.ids.len(), RULES.masked_mat.regex.len());
    }

    #[test]
    fn russian_lemma_corpus_has_zero_false_positives_and_unique_rule_ids() {
        let mut all_ids = std::collections::HashSet::new();
        for set in [
            &RULES.mat,
            &RULES.latin_mat,
            &RULES.pi_cyr,
            &RULES.pi_latin,
            &RULES.masked_mat,
        ] {
            for id in &set.ids {
                assert!(!id.is_empty());
                assert!(all_ids.insert(id.as_str()), "duplicate rule id: {id}");
            }
        }

        const SAFE_LEMMA_CORPUS: &[&str] = &[
            "употреблять",
            "оскорблять",
            "подстраховать",
            "перестраховаться",
            "застрахованный",
            "колеблется",
            "корабль",
            "кораблестроение",
            "стебель",
            "ансамбль",
            "скипидар",
            "хлебать",
            "хлебница",
            "небо",
            "небоскреб",
            "тебе",
            "себе",
            "себя",
            "учебник",
            "лечебный",
            "потребность",
            "требование",
            "потребуется",
            "вебинар",
            "дебаты",
            "дебоширить",
            "хулиган",
            "хулиганить",
            "бляшка",
            "блямба",
            "ибатуллин",
            "себастьян",
            "екатеринбург",
            "ебург",
            "наиболее",
            "ребенок",
            "гребец",
            "лебедь",
            "мебель",
            "щебень",
            "щебетать",
            "жеребец",
            "погребение",
            "гребля",
            "рублевый",
            "оглобля",
            "сабля",
            "дубляж",
            "сублимация",
            "публикация",
            "таблетка",
            "шаблон",
            "облако",
            "облепиха",
            "сближение",
            "заблуждение",
            "приближение",
            "страхование",
            "астрахань",
            "мандраж",
            "мандарин",
            "мандат",
            "мандолина",
            "команда",
            "командир",
            "командировка",
            "нормандский",
            "шаман",
            "роман",
            "мудрец",
            "мудрость",
            "мудрить",
            "премудрый",
            "шлюз",
            "шлюпка",
            "капюшон",
            "пиджак",
            "пижама",
            "эпизод",
            "пиза",
            "спираль",
            "пирог",
            "хурма",
            "хутор",
            "художник",
            "худеть",
            "пахучий",
            "лопух",
            "петух",
            "воздух",
            "духовка",
            "слух",
            "муха",
            "сухой",
            "за лупу взял и пошел",
            "от тебя ничего не скрыть",
            "3.14 даром не нужно",
            "3.14 здание красивое",
        ];
        for sample in SAFE_LEMMA_CORPUS {
            assert_eq!(
                detect_profanity(sample, &[]),
                None,
                "false positive on Russian lemma corpus entry: {sample:?}"
            );
        }
    }

    #[test]
    fn incremental_fragment_window_handles_long_short_word_streams() {
        // 30 innocent short words followed by a split profanity at the tail.
        let mut msg = "да но он мы вы ты он да но он мы вы ты он да но он мы вы ты ".to_owned();
        assert_eq!(detect_profanity(&msg, &[]), None);
        msg.push_str("х у й");
        assert_eq!(detect_profanity(&msg, &[]), Some("mat_hu"));
    }

    #[test]
    fn respects_skipped_code_entity_ranges() {
        let s = "код: `блять` норм";
        let start = s.find('`').unwrap();
        let end = s.rfind('`').unwrap() + 1;
        assert!(!contains_profanity(s, &[(start, end)]));
        assert!(!contains_profanity("хкод уй", &[(3, 8)]));
        assert!(!contains_profanity("ххуйуй", &[(2, 8)]));
        assert!(!contains_profanity("хуXй", &[(4, 5)]));
        assert!(!contains_profanity("хуй", &[(1, usize::MAX)]));
        assert!(contains_profanity("хуй код", &[(7, 9), (8, 11)]));
    }

    #[test]
    fn counts_profanity_with_split_dedup_and_cap() {
        assert_eq!(count_profanity("привет мир", &[]), 0);
        assert_eq!(count_profanity("пиздец,бля", &[]), 2);
        assert_eq!(count_profanity("х у й н я", &[]), 1);
        let spam = "бля ".repeat(50);
        assert_eq!(count_profanity(&spam, &[]), MAX_SWEARS_PER_MESSAGE);
        let analysis = analyze_profanity("ой блять и пиздец", &[]);
        assert_eq!(analysis.count, 2);
        assert!(analysis.first_rule.is_some());
    }
}
