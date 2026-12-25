use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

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

/// Checks `text` for grammar and common spelling issues in `lang` completely offline with
/// sub-millisecond latency (auto-loads system Hunspell `.dic` lazily if available on disk).
pub fn check_text(text: &str, lang: CheckLanguage) -> Vec<GrammarIssue> {
    if lang == CheckLanguage::Off || text.trim().is_empty() {
        return Vec::new();
    }
    // Skip pure LaTeX math strings
    if text.trim().starts_with('$') && text.trim().ends_with('$') {
        return Vec::new();
    }

    let mut issues = Vec::new();
    let chars: Vec<char> = text.chars().collect();

    // 1. Universal grammar rules: double spaces, space before punctuation, repeated adjacent words,
    //    and missing capitalization after sentence-ending punctuation.
    check_universal_grammar(&chars, lang, &mut issues);

    // 2. Language-specific grammar & common typo rules
    let tokens = tokenize_words(&chars);
    check_language_rules(&tokens, lang, &mut issues);

    // 3. Optional system Hunspell dictionary check (only flags words when a real system `.dic` is loaded)
    if let Some(dict) = load_hunspell_dict_cached(lang) {
        for tok in &tokens {
            if tok.word.chars().count() < 3
                || tok.word.chars().any(|c| c.is_ascii_digit())
                || tok.word.chars().all(|c| c.is_uppercase())
            {
                continue;
            }
            let lower = tok.word.to_lowercase();
            if !dict.contains(&tok.word) && !dict.contains(&lower) && !is_in_builtin_typos(&lower, lang).is_some() {
                // Only flag if not already flagged by rule engine
                if !issues.iter().any(|i| i.start_char == tok.start && i.end_char == tok.end) {
                    issues.push(GrammarIssue {
                        start_char: tok.start,
                        end_char: tok.end,
                        kind: IssueKind::Spelling,
                        message: format!("Unknown word '{}' ({})", tok.word, lang.code()),
                        suggestion: None,
                    });
                }
            }
        }
    }

    issues.sort_by_key(|i| (i.start_char, i.end_char));
    issues
}

struct WordTok {
    word: String,
    start: usize,
    end: usize,
}

fn tokenize_words(chars: &[char]) -> Vec<WordTok> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_alphabetic() {
            let start = i;
            let mut w = String::new();
            while i < chars.len() && (chars[i].is_alphabetic() || chars[i] == '\'' || chars[i] == '’') {
                w.push(chars[i]);
                i += 1;
            }
            let trimmed = w.trim_matches(|c| c == '\'' || c == '’');
            if !trimmed.is_empty() {
                out.push(WordTok {
                    word: trimmed.to_string(),
                    start,
                    end: i,
                });
            }
        } else {
            i += 1;
        }
    }
    out
}

fn check_universal_grammar(chars: &[char], lang: CheckLanguage, issues: &mut Vec<GrammarIssue>) {
    // Double spaces
    let mut i = 0;
    while i + 1 < chars.len() {
        if chars[i] == ' ' && chars[i + 1] == ' ' {
            let start = i;
            while i < chars.len() && chars[i] == ' ' {
                i += 1;
            }
            issues.push(GrammarIssue {
                start_char: start,
                end_char: i,
                kind: IssueKind::Grammar,
                message: "Extra whitespace".into(),
                suggestion: Some(" ".into()),
            });
        } else {
            i += 1;
        }
    }

    // Space before `,` `.` (French allows space before `;` `:` `!` `?` so exclude those for French)
    for idx in 1..chars.len() {
        let ch = chars[idx];
        let disallow_space = match lang {
            CheckLanguage::French => matches!(ch, ',' | '.'),
            _ => matches!(ch, ',' | '.' | ';' | ':' | '!' | '?'),
        };
        if disallow_space && chars[idx - 1] == ' ' && !(idx >= 2 && chars[idx - 2] == '.') {
            issues.push(GrammarIssue {
                start_char: idx - 1,
                end_char: idx + 1,
                kind: IssueKind::Grammar,
                message: format!("Unexpected space before '{ch}'"),
                suggestion: Some(ch.to_string()),
            });
        }
    }

    // Sentence capitalization after `. ` / `! ` / `? `
    for idx in 0..chars.len().saturating_sub(2) {
        if matches!(chars[idx], '.' | '!' | '?') && chars[idx + 1] == ' ' {
            let next = chars[idx + 2];
            if next.is_lowercase() {
                // Avoid flagging common abbreviations like `z. B.` or `e. g.`
                let short_abbrev = idx >= 1 && (idx < 2 || !chars[idx - 2].is_alphabetic());
                if !short_abbrev {
                    let up: String = next.to_uppercase().collect();
                    issues.push(GrammarIssue {
                        start_char: idx + 2,
                        end_char: idx + 3,
                        kind: IssueKind::Grammar,
                        message: "Capitalize start of sentence".into(),
                        suggestion: Some(up),
                    });
                }
            }
        }
    }
}

fn check_language_rules(tokens: &[WordTok], lang: CheckLanguage, issues: &mut Vec<GrammarIssue>) {
    // Repeated adjacent words ("the the", "der der", "la la")
    for pair in tokens.windows(2) {
        let a = pair[0].word.to_lowercase();
        let b = pair[1].word.to_lowercase();
        if a == b && a.chars().count() >= 2 && pair[1].start <= pair[0].end + 2 {
            issues.push(GrammarIssue {
                start_char: pair[0].start,
                end_char: pair[1].end,
                kind: IssueKind::Grammar,
                message: format!("Repeated word '{}'", pair[1].word),
                suggestion: Some(pair[0].word.clone()),
            });
        }
    }

    // Language-specific grammar rules
    match lang {
        CheckLanguage::English => {
            for pair in tokens.windows(2) {
                let a = pair[0].word.to_lowercase();
                let b = pair[1].word.to_lowercase();
                if a == "a" && starts_with_english_vowel_sound(&b) && pair[1].start <= pair[0].end + 2 {
                    let sug = if pair[0].word.chars().next().is_some_and(|c| c.is_uppercase()) {
                        "An"
                    } else {
                        "an"
                    };
                    issues.push(GrammarIssue {
                        start_char: pair[0].start,
                        end_char: pair[0].end,
                        kind: IssueKind::Grammar,
                        message: format!("Use '{sug}' before '{}'", pair[1].word),
                        suggestion: Some(sug.into()),
                    });
                } else if a == "an"
                    && !starts_with_english_vowel_sound(&b)
                    && !b.starts_with("hour")
                    && !b.starts_with("honest")
                    && !b.starts_with("heir")
                    && b.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                    && pair[1].start <= pair[0].end + 2
                {
                    let sug = if pair[0].word.chars().next().is_some_and(|c| c.is_uppercase()) {
                        "A"
                    } else {
                        "a"
                    };
                    issues.push(GrammarIssue {
                        start_char: pair[0].start,
                        end_char: pair[0].end,
                        kind: IssueKind::Grammar,
                        message: format!("Use '{sug}' before '{}'", pair[1].word),
                        suggestion: Some(sug.into()),
                    });
                }
            }
        }
        CheckLanguage::Italian => {
            for pair in tokens.windows(2) {
                let a = pair[0].word.to_lowercase();
                let b = pair[1].word.to_lowercase();
                if matches!(a.as_str(), "lo" | "la")
                    && b.chars().next().is_some_and(|c| matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'à' | 'è' | 'é' | 'ì' | 'ò' | 'ù'))
                    && pair[1].start <= pair[0].end + 2
                {
                    issues.push(GrammarIssue {
                        start_char: pair[0].start,
                        end_char: pair[1].end,
                        kind: IssueKind::Grammar,
                        message: format!("Elision: use \"l'{}\"", pair[1].word),
                        suggestion: Some(format!("l'{}", pair[1].word)),
                    });
                }
            }
        }
        CheckLanguage::French => {
            for pair in tokens.windows(2) {
                let a = pair[0].word.to_lowercase();
                let b = pair[1].word.to_lowercase();
                if matches!(a.as_str(), "le" | "la" | "de" | "je" | "ne" | "que")
                    && b.chars().next().is_some_and(|c| matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'é' | 'è' | 'ê'))
                    && pair[1].start <= pair[0].end + 2
                {
                    let prefix = match a.as_str() {
                        "que" => "qu'",
                        _ => &a[..1],
                    };
                    let elided = if a == "que" {
                        format!("{prefix}{}", pair[1].word)
                    } else {
                        format!("{prefix}'{}", pair[1].word)
                    };
                    issues.push(GrammarIssue {
                        start_char: pair[0].start,
                        end_char: pair[1].end,
                        kind: IssueKind::Grammar,
                        message: format!("Elision: use \"{elided}\""),
                        suggestion: Some(elided),
                    });
                }
            }
        }
        _ => {}
    }

    // Built-in high-precision spelling/typo rules across all 8 languages
    for tok in tokens {
        let low = tok.word.to_lowercase();
        if let Some(fix) = is_in_builtin_typos(&low, lang) {
            let suggestion = preserve_case(&tok.word, fix);
            issues.push(GrammarIssue {
                start_char: tok.start,
                end_char: tok.end,
                kind: IssueKind::Spelling,
                message: format!("Spelling: did you mean '{suggestion}'?"),
                suggestion: Some(suggestion),
            });
        }
    }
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

fn load_hunspell_dict_cached(lang: CheckLanguage) -> Option<&'static HashSet<String>> {
    static CACHE: OnceLock<Mutex<Vec<(CheckLanguage, Option<&'static HashSet<String>>)>>> =
        OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    let mut guard = lock.lock().ok()?;
    if let Some((_, existing)) = guard.iter().find(|(l, _)| *l == lang) {
        return *existing;
    }
    let loaded = load_hunspell_dict_disk(lang).map(|set| &*Box::leak(Box::new(set)));
    guard.push((lang, loaded));
    loaded
}

fn load_hunspell_dict_disk(lang: CheckLanguage) -> Option<HashSet<String>> {
    let mut dirs: Vec<PathBuf> = vec![
        PathBuf::from("/usr/share/hunspell"),
        PathBuf::from("/usr/share/myspell/dicts"),
        PathBuf::from("/run/current-system/sw/share/hunspell"),
    ];
    if let Ok(dicpath) = std::env::var("DICPATH") {
        for p in dicpath.split(':') {
            if !p.is_empty() {
                dirs.push(PathBuf::from(p));
            }
        }
    }
    for dir in dirs {
        for name in lang.hunspell_names() {
            let p = dir.join(name);
            if let Ok(raw) = fs::read_to_string(&p) {
                let mut set = HashSet::with_capacity(65536);
                for line in raw.lines().skip(1) {
                    let word = line.split('/').next().unwrap_or("").trim();
                    if !word.is_empty() {
                        set.insert(word.to_string());
                    }
                }
                if !set.is_empty() {
                    return Some(set);
                }
            }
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
