use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;

/// Supported offline spell & grammar checker languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckLanguage {
    Off,
    English,
    German,
    Italian,
    French,
    Spanish,
    Portuguese,
    Dutch,
    Polish,
}

impl CheckLanguage {
    pub const ALL: &'static [CheckLanguage] = &[
        Self::English,
        Self::German,
        Self::Italian,
        Self::French,
        Self::Spanish,
        Self::Portuguese,
        Self::Dutch,
        Self::Polish,
        Self::Off,
    ];

    pub fn code(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::English => "en",
            Self::German => "de",
            Self::Italian => "it",
            Self::French => "fr",
            Self::Spanish => "es",
            Self::Portuguese => "pt",
            Self::Dutch => "nl",
            Self::Polish => "pl",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::English => "English (en)",
            Self::German => "Deutsch (de)",
            Self::Italian => "Italiano (it)",
            Self::French => "Français (fr)",
            Self::Spanish => "Español (es)",
            Self::Portuguese => "Português (pt)",
            Self::Dutch => "Nederlands (nl)",
            Self::Polish => "Polski (pl)",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "disabled" => Some(Self::Off),
            "en" | "eng" | "english" | "en_us" | "en_gb" => Some(Self::English),
            "de" | "deu" | "ger" | "german" | "deutsch" | "de_de" | "de_ch" => Some(Self::German),
            "it" | "ita" | "italian" | "italiano" | "it_it" => Some(Self::Italian),
            "fr" | "fra" | "fre" | "french" | "français" | "francais" | "fr_fr" => Some(Self::French),
            "es" | "spa" | "spanish" | "español" | "espanol" => Some(Self::Spanish),
            "pt" | "por" | "portuguese" | "português" | "portugues" => Some(Self::Portuguese),
            "nl" | "nld" | "dut" | "dutch" | "nederlands" => Some(Self::Dutch),
            "pl" | "pol" | "polish" | "polski" => Some(Self::Polish),
            _ => None,
        }
    }

    pub fn next_cycle(self) -> Self {
        let idx = Self::ALL.iter().position(|&x| x == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn prev_cycle(self) -> Self {
        let idx = Self::ALL.iter().position(|&x| x == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }

    fn cache_index(self) -> Option<usize> {
        match self {
            Self::English => Some(0),
            Self::German => Some(1),
            Self::Italian => Some(2),
            Self::French => Some(3),
            Self::Spanish => Some(4),
            Self::Portuguese => Some(5),
            Self::Dutch => Some(6),
            Self::Polish => Some(7),
            Self::Off => None,
        }
    }

    fn hunspell_names(self) -> &'static [&'static str] {
        match self {
            Self::English => &["en_US.dic", "en_GB.dic", "en.dic"],
            Self::German => &["de_CH.dic", "de_DE.dic", "de_AT.dic", "de.dic"],
            Self::Italian => &["it_IT.dic", "it.dic"],
            Self::French => &["fr_FR.dic", "fr.dic"],
            Self::Spanish => &["es_ES.dic", "es.dic"],
            Self::Portuguese => &["pt_PT.dic", "pt_BR.dic", "pt.dic"],
            Self::Dutch => &["nl_NL.dic", "nl.dic"],
            Self::Polish => &["pl_PL.dic", "pl.dic"],
            Self::Off => &[],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueKind {
    Spelling,
    Grammar,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrammarIssue {
    /// Character start/end indices into the checked text.
    pub start_char: usize,
    pub end_char: usize,
    pub kind: IssueKind,
    pub message: String,
    pub suggestion: Option<String>,
}

#[derive(Clone, Copy)]
struct WordSpan<'a> {
    word: &'a str,
    start: usize,
    end: usize,
}

/// Reusable lowercase scratch buffer with a zero-allocation inline stack fast path for ASCII words.
struct LowerBuf {
    stack: [u8; 64],
    stack_len: usize,
    heap: String,
    use_heap: bool,
}

impl LowerBuf {
    #[inline]
    fn new() -> Self {
        Self {
            stack: [0u8; 64],
            stack_len: 0,
            heap: String::new(),
            use_heap: false,
        }
    }

    #[inline]
    fn set(&mut self, s: &str) {
        if s.is_ascii() && s.len() <= self.stack.len() {
            for (dst, &b) in self.stack.iter_mut().zip(s.as_bytes()) {
                *dst = b.to_ascii_lowercase();
            }
            self.stack_len = s.len();
            self.use_heap = false;
        } else {
            self.heap.clear();
            for ch in s.chars() {
                for lc in ch.to_lowercase() {
                    self.heap.push(lc);
                }
            }
            self.use_heap = true;
        }
    }

    #[inline]
    fn as_str(&self) -> &str {
        if self.use_heap {
            &self.heap
        } else {
            // SAFETY: only ASCII bytes were copied into `self.stack[..self.stack_len]`.
            unsafe { std::str::from_utf8_unchecked(&self.stack[..self.stack_len]) }
        }
    }
}

/// Fast offline dictionary membership check using the cached Hunspell `CompactDict`.
/// Returns `Some(true)` if valid, `Some(false)` if unknown, or `None` if no dictionary is installed.
pub fn lookup_dictionary_word(word: &str, lang: CheckLanguage) -> Option<bool> {
    let dict = load_hunspell_dict_cached(lang)?;
    if word.is_empty() {
        return Some(false);
    }
    if dict.contains(word) {
        return Some(true);
    }
    let mut lower = LowerBuf::new();
    lower.set(word);
    if dict.contains(lower.as_str()) {
        return Some(true);
    }
    let mut chars = lower.as_str().chars();
    if let Some(first) = chars.next() {
        let titled: String = first.to_uppercase().chain(chars).collect();
        if dict.contains(&titled) {
            return Some(true);
        }
    }
    Some(false)
}

/// Checks `text` for grammar and common spelling issues in `lang` completely offline with
/// sub-millisecond latency (auto-loads system Hunspell `.dic` lazily if available on disk).
pub fn check_text(text: &str, lang: CheckLanguage) -> Vec<GrammarIssue> {
    let trimmed = text.trim();
    if lang == CheckLanguage::Off || trimmed.is_empty() {
        return Vec::new();
    }
    // Skip pure LaTeX math strings
    if trimmed.starts_with('$') && trimmed.ends_with('$') {
        return Vec::new();
    }

    let mut issues = Vec::new();
    let dict = load_hunspell_dict_cached(lang);

    let mut prev_tok: Option<WordSpan<'_>> = None;
    let mut prev_lower = LowerBuf::new();
    let mut cur_lower = LowerBuf::new();

    // Single-pass scan over `text.char_indices()` for universal grammar + word tokenization
    let mut prev4: Option<char> = None;
    let mut prev3: Option<char> = None;
    let mut prev2: Option<char> = None;
    let mut prev1: Option<char> = None;
    let mut space_run_start: Option<usize> = None;
    let mut word_start: Option<(usize, usize)> = None; // (byte_idx, char_idx)
    let mut char_idx = 0usize;

    for (byte_idx, ch) in text.char_indices() {
        // 1a. Double spaces
        if ch == ' ' {
            if space_run_start.is_none() {
                space_run_start = Some(char_idx);
            }
        } else if let Some(run_start) = space_run_start.take() {
            if char_idx - run_start >= 2 {
                issues.push(GrammarIssue {
                    start_char: run_start,
                    end_char: char_idx,
                    kind: IssueKind::Grammar,
                    message: "Extra whitespace".into(),
                    suggestion: Some(" ".into()),
                });
            }
        }

        // 1b. Space before `,` `.` (French allows space before `;` `:` `!` `?`)
        if prev1 == Some(' ') {
            let disallow_space = match lang {
                CheckLanguage::French => matches!(ch, ',' | '.'),
                _ => matches!(ch, ',' | '.' | ';' | ':' | '!' | '?'),
            };
            if disallow_space && prev2 != Some('.') {
                issues.push(GrammarIssue {
                    start_char: char_idx - 1,
                    end_char: char_idx + 1,
                    kind: IssueKind::Grammar,
                    message: format!("Unexpected space before '{ch}'"),
                    suggestion: Some(ch.to_string()),
                });
            }
        }

        // 1c. Sentence capitalization after `. ` / `! ` / `? `
        if char_idx >= 2
            && prev1 == Some(' ')
            && matches!(prev2, Some('.' | '!' | '?'))
            && ch.is_lowercase()
        {
            let punct_idx = char_idx - 2;
            let short_abbrev = punct_idx >= 1
                && (punct_idx < 2 || !prev4.is_some_and(|c| c.is_alphabetic()));
            if !short_abbrev {
                let up: String = ch.to_uppercase().collect();
                issues.push(GrammarIssue {
                    start_char: char_idx,
                    end_char: char_idx + 1,
                    kind: IssueKind::Grammar,
                    message: "Capitalize start of sentence".into(),
                    suggestion: Some(up),
                });
            }
        }

        // 2. Streaming word tokenization & rule/dictionary evaluation
        if let Some((wb, wc)) = word_start {
            if !(ch.is_alphabetic() || ch == '\'' || ch == '’') {
                word_start = None;
                let raw = &text[wb..byte_idx];
                let w = raw.trim_matches(|c| c == '\'' || c == '’');
                if !w.is_empty() {
                    let tok = WordSpan {
                        word: w,
                        start: wc,
                        end: char_idx,
                    };
                    process_word_token(
                        tok,
                        &mut prev_tok,
                        &mut prev_lower,
                        &mut cur_lower,
                        lang,
                        dict,
                        &mut issues,
                    );
                }
            }
        } else if ch.is_alphabetic() {
            word_start = Some((byte_idx, char_idx));
        }

        prev4 = prev3;
        prev3 = prev2;
        prev2 = prev1;
        prev1 = Some(ch);
        char_idx += 1;
    }

    // Flush trailing whitespace run
    if let Some(run_start) = space_run_start {
        if char_idx - run_start >= 2 {
            issues.push(GrammarIssue {
                start_char: run_start,
                end_char: char_idx,
                kind: IssueKind::Grammar,
                message: "Extra whitespace".into(),
                suggestion: Some(" ".into()),
            });
        }
    }

    // Flush trailing word token
    if let Some((wb, wc)) = word_start {
        let raw = &text[wb..];
        let w = raw.trim_matches(|c| c == '\'' || c == '’');
        if !w.is_empty() {
            let tok = WordSpan {
                word: w,
                start: wc,
                end: char_idx,
            };
            process_word_token(
                tok,
                &mut prev_tok,
                &mut prev_lower,
                &mut cur_lower,
                lang,
                dict,
                &mut issues,
            );
        }
    }

    if issues.len() > 1 {
        issues.sort_by_key(|i| (i.start_char, i.end_char));
    }
    issues
}

fn process_word_token<'a>(
    tok: WordSpan<'a>,
    prev_tok: &mut Option<WordSpan<'a>>,
    prev_lower: &mut LowerBuf,
    cur_lower: &mut LowerBuf,
    lang: CheckLanguage,
    dict: Option<&'static CompactDict>,
    issues: &mut Vec<GrammarIssue>,
) {
    cur_lower.set(tok.word);
    let cur_low = cur_lower.as_str();

    if let Some(prev) = *prev_tok {
        if tok.start <= prev.end + 2 {
            let prev_low = prev_lower.as_str();

            // Repeated adjacent words ("the the", "der der", "la la")
            if prev_low == cur_low && prev_low.chars().count() >= 2 {
                issues.push(GrammarIssue {
                    start_char: prev.start,
                    end_char: tok.end,
                    kind: IssueKind::Grammar,
                    message: format!("Repeated word '{}'", tok.word),
                    suggestion: Some(prev.word.to_string()),
                });
            }

            // Language-specific pair grammar rules
            match lang {
                CheckLanguage::English => {
                    if prev_low == "a" && starts_with_english_vowel_sound(cur_low) {
                        let sug = if prev.word.chars().next().is_some_and(|c| c.is_uppercase()) {
                            "An"
                        } else {
                            "an"
                        };
                        issues.push(GrammarIssue {
                            start_char: prev.start,
                            end_char: prev.end,
                            kind: IssueKind::Grammar,
                            message: format!("Use '{sug}' before '{}'", tok.word),
                            suggestion: Some(sug.into()),
                        });
                    } else if prev_low == "an"
                        && !starts_with_english_vowel_sound(cur_low)
                        && !cur_low.starts_with("hour")
                        && !cur_low.starts_with("honest")
                        && !cur_low.starts_with("heir")
                        && cur_low
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_alphabetic())
                    {
                        let sug = if prev.word.chars().next().is_some_and(|c| c.is_uppercase()) {
                            "A"
                        } else {
                            "a"
                        };
                        issues.push(GrammarIssue {
                            start_char: prev.start,
                            end_char: prev.end,
                            kind: IssueKind::Grammar,
                            message: format!("Use '{sug}' before '{}'", tok.word),
                            suggestion: Some(sug.into()),
                        });
                    }
                }
                CheckLanguage::Italian => {
                    if matches!(prev_low, "lo" | "la")
                        && cur_low.chars().next().is_some_and(|c| {
                            matches!(
                                c,
                                'a' | 'e' | 'i' | 'o' | 'u' | 'à' | 'è' | 'é' | 'ì' | 'ò' | 'ù'
                            )
                        })
                    {
                        issues.push(GrammarIssue {
                            start_char: prev.start,
                            end_char: tok.end,
                            kind: IssueKind::Grammar,
                            message: format!("Elision: use \"l'{}\"", tok.word),
                            suggestion: Some(format!("l'{}", tok.word)),
                        });
                    }
                }
                CheckLanguage::French => {
                    if matches!(prev_low, "le" | "la" | "de" | "je" | "ne" | "que")
                        && cur_low.chars().next().is_some_and(|c| {
                            matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'é' | 'è' | 'ê')
                        })
                    {
                        let elided = if prev_low == "que" {
                            format!("qu'{}", tok.word)
                        } else {
                            format!("{}'{}", &prev_low[..1], tok.word)
                        };
                        issues.push(GrammarIssue {
                            start_char: prev.start,
                            end_char: tok.end,
                            kind: IssueKind::Grammar,
                            message: format!("Elision: use \"{elided}\""),
                            suggestion: Some(elided),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    // Built-in high-precision spelling/typo rules across all 8 languages
    if let Some(fix) = is_in_builtin_typos(cur_low, lang) {
        let suggestion = preserve_case(tok.word, fix);
        issues.push(GrammarIssue {
            start_char: tok.start,
            end_char: tok.end,
            kind: IssueKind::Spelling,
            message: format!("Spelling: did you mean '{suggestion}'?"),
            suggestion: Some(suggestion),
        });
    } else if let Some(dict) = dict {
        // Optional system Hunspell dictionary check (only flags words when a real `.dic` is loaded)
        let long_enough = if tok.word.is_ascii() {
            tok.word.len() >= 3
        } else {
            tok.word.chars().count() >= 3
        };
        if long_enough
            && !tok.word.bytes().any(|b| b.is_ascii_digit())
            && !tok.word.chars().all(|c| c.is_uppercase())
            && !dict.contains(tok.word)
            && !dict.contains(cur_low)
        {
            issues.push(GrammarIssue {
                start_char: tok.start,
                end_char: tok.end,
                kind: IssueKind::Spelling,
                message: format!("Unknown word '{}' ({})", tok.word, lang.code()),
                suggestion: None,
            });
        }
    }

    std::mem::swap(prev_lower, cur_lower);
    *prev_tok = Some(tok);
}

fn starts_with_english_vowel_sound(w: &str) -> bool {
    let Some(first) = w.chars().next() else {
        return false;
    };
    if !matches!(first, 'a' | 'e' | 'i' | 'o' | 'u') {
        return false;
    }
    // Common consonant-sounding 'u'/'e' words ("university", "unit", "user", "european", "one")
    !(w.starts_with("uni")
        || w.starts_with("use")
        || w.starts_with("eu")
        || w.starts_with("one")
        || w.starts_with("once"))
}

fn preserve_case(orig: &str, fix: &str) -> String {
    if orig.chars().next().is_some_and(|c| c.is_uppercase()) {
        let mut c = fix.chars();
        match c.next() {
            Some(first) => first.to_uppercase().collect::<String>() + c.as_str(),
            None => String::new(),
        }
    } else {
        fix.to_string()
    }
}

fn is_in_builtin_typos(lower: &str, lang: CheckLanguage) -> Option<&'static str> {
    match lang {
        CheckLanguage::English => match lower {
            "teh" => Some("the"),
            "recieve" => Some("receive"),
            "seperate" => Some("separate"),
            "occured" => Some("occurred"),
            "definately" | "definatly" => Some("definitely"),
            "accomodate" => Some("accommodate"),
            "wierd" => Some("weird"),
            "untill" => Some("until"),
            "beleive" => Some("believe"),
            "acheive" => Some("achieve"),
            "becuase" | "beacuse" => Some("because"),
            "enviroment" => Some("environment"),
            "goverment" => Some("government"),
            "independant" => Some("independent"),
            "neccessary" | "necesary" => Some("necessary"),
            "occurence" => Some("occurrence"),
            "persistant" => Some("persistent"),
            "publically" => Some("publicly"),
            "refered" => Some("referred"),
            "thier" => Some("their"),
            "wich" => Some("which"),
            "alright" => Some("all right"),
            "alot" => Some("a lot"),
            _ => None,
        },
        CheckLanguage::German => match lower {
            "vieleicht" | "villeicht" => Some("vielleicht"),
            "standart" => Some("Standard"),
            "nämlich" => None,
            "nähmlich" => Some("nämlich"),
            "seid" => None,
            "eigendlich" => Some("eigentlich"),
            "warscheinlich" => Some("wahrscheinlich"),
            "maschiene" => Some("Maschine"),
            "intressant" | "interressant" => Some("interessant"),
            "agressiv" => Some("aggressiv"),
            "bisschen" => None,
            "bischen" => Some("bisschen"),
            "deswegen" => None,
            "desswegen" => Some("deswegen"),
            "entgültig" => Some("endgültig"),
            "rythmus" => Some("Rhythmus"),
            "komentieren" => Some("kommentieren"),
            "paralel" => Some("parallel"),
            "symetrisch" => Some("symmetrisch"),
            "verhältniss" => Some("Verhältnis"),
            "ergebniss" => Some("Ergebnis"),
            _ => None,
        },
        CheckLanguage::Italian => match lower {
            "perche" => Some("perché"),
            "poiche" => Some("poiché"),
            "cosi" => Some("così"),
            "piu" => Some("più"),
            "puo" => Some("può"),
            "qual'è" | "qual'e" => Some("qual è"),
            "un'altro" => Some("un altro"),
            "accelera" => None,
            "accellerare" => Some("accelerare"),
            "efficenza" => Some("efficienza"),
            "sufficente" => Some("sufficiente"),
            "coscenza" => Some("coscienza"),
            "ingegniere" => Some("ingegnere"),
            _ => None,
        },
        CheckLanguage::French => match lower {
            "beacoup" | "beucoup" => Some("beaucoup"),
            "parceque" => Some("parce que"),
            "malgres" => Some("malgré"),
            "developpement" => Some("développement"),
            "environement" => Some("environnement"),
            "language" => Some("langage"),
            "acceuil" => Some("accueil"),
            "apparament" => Some("apparemment"),
            "bientot" => Some("bientôt"),
            "evidemment" => Some("évidemment"),
            "interessant" => Some("intéressant"),
            "toujour" => Some("toujours"),
            _ => None,
        },
        CheckLanguage::Spanish => match lower {
            "tambien" => Some("también"),
            "despues" => Some("después"),
            "porqe" => Some("porque"),
            "haci" => Some("así"),
            "haber" => None,
            "abeces" => Some("a veces"),
            "atraves" => Some("a través"),
            "exito" => Some("éxito"),
            "mas" => None,
            _ => None,
        },
        CheckLanguage::Portuguese => match lower {
            "tambem" => Some("também"),
            "voce" => Some("você"),
            "nao" => Some("não"),
            "entao" => Some("então"),
            "porisso" => Some("por isso"),
            "derepente" => Some("de repente"),
            _ => None,
        },
        CheckLanguage::Dutch => match lower {
            "misschein" | "mischien" => Some("misschien"),
            "interessant" => None,
            "intressant" => Some("interessant"),
            "onmiddelijk" => Some("onmiddellijk"),
            "waarschijnlijk" => None,
            "warschijnlijk" => Some("waarschijnlijk"),
            _ => None,
        },
        CheckLanguage::Polish => match lower {
            "ktory" => Some("który"),
            "poniewaz" => Some("ponieważ"),
            "rowniez" => Some("również"),
            "wogle" | "wogole" => Some("w ogóle"),
            "naprawde" => Some("naprawdę"),
            _ => None,
        },
        CheckLanguage::Off => None,
    }
}

/// Compact, zero-leak sorted flat byte-blob dictionary (2 allocations total vs ~65k `String`s).
struct CompactDict {
    buf: Vec<u8>,
    offsets: Vec<u32>,
}

impl CompactDict {
    #[inline]
    fn contains(&self, word: &str) -> bool {
        let needle = word.as_bytes();
        let n = self.offsets.len().saturating_sub(1);
        let mut lo = 0usize;
        let mut hi = n;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let start = self.offsets[mid] as usize;
            let end = self.offsets[mid + 1] as usize;
            match self.buf[start..end].cmp(needle) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return true,
            }
        }
        false
    }
}

fn load_hunspell_dict_cached(lang: CheckLanguage) -> Option<&'static CompactDict> {
    let idx = lang.cache_index()?;
    static DICT_CACHE: [OnceLock<Option<CompactDict>>; 8] = [const { OnceLock::new() }; 8];
    DICT_CACHE[idx]
        .get_or_init(|| load_hunspell_dict_disk(lang))
        .as_ref()
}

fn load_hunspell_dict_disk(lang: CheckLanguage) -> Option<CompactDict> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(extra) = std::env::var("COVALENCE_HUNSPELL_DIRS") {
        for p in extra.split(':') {
            if !p.is_empty() {
                dirs.push(PathBuf::from(p));
            }
        }
    }
    if let Ok(dicpath) = std::env::var("DICPATH") {
        for p in dicpath.split(':') {
            if !p.is_empty() {
                dirs.push(PathBuf::from(p));
            }
        }
    }
    dirs.push(PathBuf::from("/usr/share/hunspell"));
    dirs.push(PathBuf::from("/usr/share/myspell/dicts"));
    dirs.push(PathBuf::from("/run/current-system/sw/share/hunspell"));

    for dir in dirs {
        for name in lang.hunspell_names() {
            let p = dir.join(name);
            let Ok(bytes) = fs::read(&p) else {
                continue;
            };
            // Support both UTF-8 (`en_US.dic`) and ISO-8859-1 / Latin-1 (`de_DE.dic` from LibreOffice!)
            let raw = match String::from_utf8(bytes) {
                Ok(s) => s,
                Err(e) => e.into_bytes().into_iter().map(|b| b as char).collect(),
            };
            let mut words: Vec<&str> = Vec::with_capacity(65536);
            for line in raw.lines().skip(1) {
                let word = line.split('/').next().unwrap_or("").trim();
                if !word.is_empty() {
                    words.push(word);
                }
            }
            if words.is_empty() {
                continue;
            }
            words.sort_unstable();
            words.dedup();
            let total_bytes: usize = words.iter().map(|w| w.len()).sum();
            if total_bytes > u32::MAX as usize {
                continue;
            }
            let mut buf = Vec::with_capacity(total_bytes);
            let mut offsets = Vec::with_capacity(words.len() + 1);
            offsets.push(0u32);
            for w in words {
                buf.extend_from_slice(w.as_bytes());
                offsets.push(buf.len() as u32);
            }
            return Some(CompactDict { buf, offsets });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_en_de_it_fr_spelling_and_grammar_offline() {
        let en = check_text("This is a apple and teh the test.", CheckLanguage::English);
        assert!(en.iter().any(|i| i.suggestion.as_deref() == Some("an")));
        assert!(en.iter().any(|i| i.suggestion.as_deref() == Some("the")));

        let de = check_text("Das ist standart und vieleicht richtig.", CheckLanguage::German);
        assert!(de.iter().any(|i| i.suggestion.as_deref() == Some("Standard")));
        assert!(de.iter().any(|i| i.suggestion.as_deref() == Some("vielleicht")));

        let it = check_text("la acqua perche", CheckLanguage::Italian);
        assert!(it.iter().any(|i| i.suggestion.as_deref() == Some("l'acqua")));
        assert!(it.iter().any(|i| i.suggestion.as_deref() == Some("perché")));

        let fr = check_text("le arbre beacoup", CheckLanguage::French);
        assert!(fr.iter().any(|i| i.suggestion.as_deref() == Some("l'arbre")));
        assert!(fr.iter().any(|i| i.suggestion.as_deref() == Some("beaucoup")));
    }
}
