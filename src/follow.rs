//! Finds the place in a script that was just read aloud, although speech is
//! never word for word and neither is the transcript.

use crate::settings::CameraLayout;
use crate::speech::Span;
use crate::transcribe::Word;

/// A word to be read, and where it stands in the script.
#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    word: String,
    /// Line number, and characters into it.
    pub line: usize,
    pub offset: usize,
    /// Number of the sentence it is in.
    sentence: usize,
}

/// The layout a script line switches to, if it is a cue such as `[split]`.
pub fn cue(line: &str) -> Option<CameraLayout> {
    CameraLayout::parse(line.trim().strip_prefix('[')?.strip_suffix(']')?)
}

fn plain(word: &str) -> String {
    word.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Letters, which are not bytes: those of Hindi take three each.
fn letters(word: &str) -> usize {
    word.chars().count()
}

/// Whether a sentence ends with this written word.
fn ends_sentence(piece: &str) -> bool {
    let piece = piece.trim_end_matches(['"', '”', '’', ')', '*', '_']);
    piece.ends_with(['.', '!', '?', '…', '。', '！', '？', '।', '؟', '۔'])
}

/// A number as it is read out: "two thousand four hundred".
fn number(n: u64) -> Vec<&'static str> {
    const SMALL: [&str; 20] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve",
        "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen",
    ];
    const TENS: [&str; 10] = ["", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety"];
    let more = |rest: u64| if rest > 0 { number(rest) } else { Vec::new() };
    match n {
        0..20 => vec![SMALL[n as usize]],
        20..100 => [vec![TENS[n as usize / 10]], more(n % 10)].concat(),
        100..1000 => [number(n / 100), vec!["hundred"], more(n % 100)].concat(),
        _ => {
            let (size, name) = [(1_000_000_000, "billion"), (1_000_000, "million"), (1000, "thousand")]
                .into_iter()
                .find(|(size, _)| n >= *size)
                .unwrap_or((1000, "thousand"));
            [number(n / size), vec![name], more(n % size)].concat()
        }
    }
}

/// The words that are said for one written word: "$29" is three, and "week
/// 2" sounds like "week two".
fn spoken(piece: &str) -> Vec<String> {
    if !piece.contains(|c: char| c.is_ascii_digit()) {
        return Some(plain(piece)).filter(|w| !w.is_empty()).into_iter().collect();
    }
    let mut out: Vec<String> = Vec::new();
    // Thousands are written 2,400 and decimals 3.5.
    let piece = piece.replace(',', "");
    let mut rest = piece.trim_end_matches(['.', '!', '?', ':', ';']);
    while let Some(c) = rest.chars().next() {
        let same = |x: char| if c.is_ascii_digit() { x.is_ascii_digit() } else { !x.is_ascii_digit() };
        let end = rest.find(|x: char| !same(x)).unwrap_or(rest.len());
        let run = &rest[..end];
        match run.parse::<u64>() {
            Ok(n) if n < 1_000_000_000_000 => out.extend(number(n).into_iter().map(String::from)),
            _ if run == "." => out.push("point".into()),
            _ => out.extend(run.split(|c: char| !c.is_alphanumeric()).map(plain).filter(|w| !w.is_empty())),
        }
        rest = &rest[end..];
    }
    let unit = [('$', "dollars"), ('€', "euros"), ('£', "pounds"), ('₹', "rupees"), ('%', "percent")];
    out.extend(unit.iter().filter(|u| piece.contains(u.0)).map(|u| u.1.to_string()));
    out
}

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().flat_map(spoken).collect()
}

/// The words of a script that are read out: all but its cues.
pub fn tokens(script: &str) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::new();
    let mut sentence = 0;
    for (line, text) in script.lines().enumerate() {
        if cue(text).is_some() {
            continue;
        }
        sentence += 1;
        for piece in text.split_whitespace() {
            let at = piece.as_ptr() as usize - text.as_ptr() as usize;
            let offset = text[..at].chars().count();
            out.extend(spoken(piece).into_iter().map(|word| Token { word, line, offset, sentence }));
            if ends_sentence(piece) {
                sentence += 1;
            }
        }
    }
    out
}

/// How much two words have in common, letter by letter: 1 for the same, 0
/// for nothing or too short to tell. A transcriber writes "site" for "side".
fn likeness(a: &str, b: &str) -> f32 {
    if a == b {
        return 1.0;
    }
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let (short, long) = (a.len().min(b.len()), a.len().max(b.len()));
    if short < 4 || short * 2 < long {
        return 0.0;
    }
    // Letters to change, add, or leave out.
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let next = (diagonal + usize::from(x != y)).min(row[j] + 1).min(row[j + 1] + 1);
            diagonal = std::mem::replace(&mut row[j + 1], next);
        }
    }
    1.0 - row[b.len()] as f32 / a.len().max(b.len()) as f32
}

/// Whether two words sound alike enough to be a transcription slip: equal,
/// or one letter apart ("site" for "side") when long enough to tell.
fn alike(a: &str, b: &str) -> bool {
    likeness(a, b) >= 0.75
}

/// A place in the script that was read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Place {
    /// First token read, and the one after the last.
    pub from: usize,
    pub to: usize,
    /// Share of the spoken words that match the script.
    pub accuracy: f32,
}

/// A run of spoken words found in the script.
#[derive(Debug)]
struct Match {
    /// First token, and the one after the last.
    from: usize,
    to: usize,
    /// First spoken word, and the one after the last.
    start: usize,
    end: usize,
    pairs: Vec<Pair>,
}

/// A spoken word that stands for `tokens` words of the script from `token`
/// on, and how well it fits.
#[derive(Debug, Clone, Copy)]
struct Pair {
    word: usize,
    token: usize,
    tokens: usize,
    fit: f32,
}

impl Match {
    /// Spoken words that fit.
    fn hits(&self) -> f32 {
        self.pairs.iter().map(|p| p.fit).sum()
    }
}

/// The run of words in `said` that fits `script` best, for someone who was
/// at token `near`: a local alignment, slips allowed. A name may be heard as
/// two words, or two words as one.
fn align(script: &[Token], said: &[String], near: usize) -> Option<Match> {
    #[derive(Clone, Copy, PartialEq)]
    enum Step {
        Start,
        /// So many spoken words for so many tokens.
        Pair(u8, u8),
        Extra,
        Skipped,
    }
    let width = script.len() + 1;
    let mut cells = vec![(0.0f32, Step::Start); (said.len() + 1) * width];
    let mut best = (0.0f32, 0, 0);
    // What a pair of words says for being at the right place.
    let worth = |k: f32| if k >= 0.75 { 2.0 } else if k >= 0.55 { 0.5 } else { -1.0 };
    // "Mode Alio" for "Modalio", "Searches" for "search is".
    let joined = |a: &str, b: &str, whole: &str| {
        let close = letters(whole) >= 5 && (letters(a) + letters(b)).abs_diff(letters(whole)) <= 2;
        close && likeness(&[a, b].concat(), whole) >= 0.75
    };
    for i in 1..=said.len() {
        for j in 1..=script.len() {
            let score = |di: usize, dj: usize| cells[(i - di) * width + j - dj].0;
            let (word, token) = (&said[i - 1], &script[j - 1].word);
            let mut cell = (score(1, 1) + worth(likeness(word, token)), Step::Pair(1, 1));
            let mut others = vec![(score(1, 0) - 0.8, Step::Extra), (score(0, 1) - 0.8, Step::Skipped)];
            let apart = !alike(word, token);
            if apart && i > 1 && !alike(&said[i - 2], token) && joined(&said[i - 2], word, token) {
                others.push((score(2, 1) + 2.4, Step::Pair(2, 1)));
            }
            if apart && j > 1 && !alike(word, &script[j - 2].word) && joined(&script[j - 2].word, token, word) {
                others.push((score(1, 2) + 2.4, Step::Pair(1, 2)));
            }
            cell = others.into_iter().fold(cell, |a, b| if b.0 > a.0 { b } else { a });
            if cell.0 <= 0.0 {
                continue;
            }
            cells[i * width + j] = cell;
            // Of equal places, the one nearest to where we were wins.
            let value = cell.0 - (j.abs_diff(near + said.len()) as f32 * 0.02).min(3.0);
            if matches!(cell.1, Step::Pair(..)) && value > best.0 {
                best = (value, i, j);
            }
        }
    }
    let (_, end, to) = best;
    let (mut i, mut j) = (end, to);
    let mut pairs = Vec::new();
    while cells[i * width + j].0 > 0.0 {
        match cells[i * width + j].1 {
            Step::Pair(words, tokens) => {
                let (di, dj) = (words as usize, tokens as usize);
                let fit = if di + dj > 2 { 1.0 } else { likeness(&said[i - 1], &script[j - 1].word) };
                let fit = if fit >= 0.75 { 1.0 } else if fit >= 0.55 { 0.5 } else { 0.0 };
                pairs.extend((i - di..i).rev().map(|word| Pair { word, token: j - dj, tokens: dj, fit }));
                (i, j) = (i - di, j - dj);
            }
            Step::Extra => i -= 1,
            Step::Skipped => j -= 1,
            Step::Start => break,
        }
    }
    pairs.reverse();
    Some(Match { from: j, to, start: i, end, pairs }).filter(|m| !m.pairs.is_empty())
}

/// Where in `script` the words of `said` were read, looking around token
/// `near` first. `None` when it was something else, or too little to tell.
fn find(script: &[Token], said: &[String], near: usize) -> Option<Match> {
    const BACK: usize = 80;
    const AHEAD: usize = 90;
    let first = near.saturating_sub(BACK).min(script.len());
    let window = &script[first..script.len().min(near + AHEAD)];
    let good = |m: &Match, least: f32| {
        let hits = m.hits();
        let whole = m.end - m.start == said.len();
        let long: usize = said[m.start..m.end].iter().map(|w| letters(w)).sum();
        // One common word proves nothing, unless the line is that short.
        let enough = hits >= least || whole && hits >= (m.end - m.start) as f32 && (m.pairs.len() >= 2 || long >= 8);
        let read: f32 = m.pairs.iter().map(|p| p.fit * p.tokens as f32).sum();
        enough && hits >= 0.55 * (m.end - m.start) as f32 && read >= 0.55 * (m.to - m.from) as f32
    };
    // A short line with a name in it: its letters, wherever the words end.
    let spelled = || {
        let sound = said.concat();
        // A short word at the end that does not fit is one broken off.
        let last = said.last().filter(|_| said.len() <= 4 && letters(&sound) >= 8)?;
        let whole = |t: &Token| letters(last) > 3 || t.word == *last;
        let places = (first..first + window.len()).flat_map(|from| (1..=said.len() + 1).map(move |n| (from, from + n)));
        let fits = places.filter(|p| p.1 <= script.len() && whole(&script[p.1 - 1])).filter_map(|(from, to)| {
            let fit = likeness(&sound, &script[from..to].iter().map(|t| t.word.as_str()).collect::<String>());
            (fit >= 0.75).then_some((fit - from.abs_diff(near) as f32 * 0.002, from, to))
        });
        let (_, from, to) = fits.max_by(|a, b| a.0.total_cmp(&b.0))?;
        let pair = |word| Pair { word, token: from + word * (to - from) / said.len(), tokens: 1, fit: 1.0 };
        Some(Match { from, to, start: 0, end: said.len(), pairs: (0..said.len()).map(pair).collect() })
    };
    let here = align(window, said, near - first).filter(|m| good(m, 3.0)).map(|mut m| {
        m.from += first;
        m.to += first;
        m.pairs.iter_mut().for_each(|p| p.token += first);
        m
    });
    // Far away, as when it all starts over, it takes more to be sure.
    here.or_else(spelled).or_else(|| align(script, said, near).filter(|m| said.len() >= 5 && good(m, 5.0)))
}

/// Everything in `said` that was read from `script`, in the order it was
/// said: a line begun again, or lines in another order, are several places.
fn find_all(script: &[Token], said: &[String], near: usize) -> Vec<Match> {
    let Some(m) = find(script, said, near) else { return Vec::new() };
    let mut before = find_all(script, &said[..m.start], near);
    // "Stop using... stop using it": too short to be found on its own.
    if before.is_empty() {
        if let Some(count) = begun(script, m.from, &said[..m.start]) {
            let pairs = (0..count).map(|k| Pair { word: k, token: m.from + k, tokens: 1, fit: 1.0 }).collect();
            before.push(Match { from: m.from, to: m.from + count, start: 0, end: m.start, pairs });
        }
    }
    let after = find_all(script, &said[m.end..], m.to);
    let shift = m.end;
    before.push(m);
    before.extend(after.into_iter().map(|mut m| {
        m.start += shift;
        m.end += shift;
        m.pairs.iter_mut().for_each(|p| p.word += shift);
        m
    }));
    before
}

/// Whether this is only what people say between two tries of a line: "hold on,
/// let me do that again". Every word has to be one of these, and one of them
/// one of the first.
fn is_excuse(said: &[String]) -> bool {
    const SORRY: [&str; 25] = [
        "sorry", "wait", "no", "nope", "oops", "whoops", "again", "okay", "ok", "um", "uh", "hmm", "ugh", "ah", "oh",
        "hold", "stop", "retake", "scratch", "more", "over", "top", "bad", "damn", "shit",
    ];
    const FILLING: [&str; 46] = [
        "i", "im", "ill", "me", "my", "we", "let", "lets", "us", "do", "did", "say", "said", "try", "go", "start",
        "take", "re", "cut", "that", "thats", "this", "it", "the", "a", "one", "once", "time", "second", "moment",
        "from", "to", "on", "in", "was", "is", "what", "so", "and", "but", "well", "just", "please", "wrong", "mean",
        "back",
    ];
    let sorry = |w: &String| SORRY.contains(&&**w);
    said.iter().any(sorry) && said.iter().all(|w| sorry(w) || FILLING.contains(&&**w))
}

/// Whether `said` is an attempt at the line from token `first` on that broke
/// off: its first words, perhaps the beginning of one more, and perhaps an
/// excuse. With anything else after them it is a remark that begins alike.
/// Returns how many words were read.
fn begun(script: &[Token], first: usize, said: &[String]) -> Option<usize> {
    let line = script.get(first..)?;
    let count = said.iter().zip(line).take_while(|(w, t)| alike(w, &t.word)).count();
    if count == 0 {
        return None;
    }
    let rest = &said[count..];
    if rest.is_empty() || is_excuse(rest) {
        return Some(count);
    }
    // The beginning of one more word. One letter of it is little to tell by,
    // unless there were more words before it, or there is an excuse after it.
    let same = |w: &str, t: &str| w.chars().zip(t.chars()).take_while(|(a, b)| a == b).count();
    let least = if count > 1 || is_excuse(&rest[1..]) { 1 } else { letters(&rest[0]).min(2) };
    let stub = line.get(count).is_some_and(|t| same(&rest[0], &t.word) >= least);
    (stub && (rest.len() == 1 || is_excuse(&rest[1..]))).then_some(count)
}

/// A stretch of the script, read aloud from second `from` to `to`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reading {
    pub from: f64,
    pub to: f64,
    /// First token read, and the one after the last.
    pub first: usize,
    pub end: usize,
    pub accuracy: f32,
    /// Whether it is the script that was read, and not a remark that shares a
    /// few words with it. Such a one replaces nothing and is never dropped.
    pub sure: bool,
}

/// Share of a sentence that has to be from the script to be sure of that.
const SURE: f32 = 0.6;

/// Whether the tokens `from..to` are one sentence, all of it.
fn is_sentence(script: &[Token], from: usize, to: usize) -> bool {
    let other = |t: Option<&Token>| t.is_none_or(|t| t.sentence != script[from].sentence);
    script[from].sentence == script[to - 1].sentence
        && other(from.checked_sub(1).and_then(|k| script.get(k)))
        && other(script.get(to))
}

/// Letters a second that nobody goes below or beyond: 15 are usual, 22 fast.
const SLOWEST: f64 = 3.0;
const FASTEST: f64 = 26.0;

/// Whether so few letters cannot be all that was said in so many seconds.
fn missed_most(letters: f64, seconds: f64) -> bool {
    letters + 4.0 < SLOWEST * seconds
}

/// What was read of `script` in one go: `said`, from second `from` to `to`,
/// by someone who was at token `near`. Each sentence is a reading of its own,
/// so that it can be replaced by a later one of it alone. The place is where
/// all of that is, and ends where the speaker is now. What else was said comes
/// last.
pub fn read(
    script: &[Token],
    said: &[Word],
    (from, to): Span,
    near: usize,
) -> Option<(Place, Vec<Reading>, Vec<Aside>)> {
    // A written word can be several spoken ones.
    let (words, written): (Vec<String>, Vec<usize>) =
        said.iter().enumerate().flat_map(|(i, w)| spoken(&w.text).into_iter().map(move |s| (s, i))).unzip();
    let found = find_all(script, &words, near);
    let start = |w: usize| if w == 0 { from } else { said[written[w]].from.clamp(from, to) };
    let until = |w: usize| if w == words.len() { to } else { start(w) };
    // Each with its words.
    let mut parts: Vec<(usize, usize, Reading)> = Vec::new();
    for m in &found {
        // The words that were read of each sentence.
        for part in m.pairs.chunk_by(|a, b| script[a.token].sentence == script[b.token].sentence) {
            let sentence = script[part[0].token].sentence;
            let within = |t: usize| script.get(t).is_some_and(|t| t.sentence == sentence);
            let (mut first, a) = (part[0].token, part[0].word);
            let last = part[part.len() - 1];
            // Up to where the next sentence begins, or the match ends.
            let next = m.pairs.iter().map(|p| p.word).find(|&w| w > last.word);
            let mut b = next.unwrap_or(m.end);
            // Its last words may have been misheard, but they were said.
            let mut end = last.token + last.tokens;
            let missed = (b - last.word - 1).min(2);
            end += (end..end + missed).take_while(|&t| within(t)).count();
            // A word broken off at the very end was not read.
            let stub = words.last().filter(|w| last.word + 1 == words.len() && last.tokens == 1 && letters(w) >= 2);
            let whole = &script[last.token].word;
            if stub.is_some_and(|w| letters(whole) > letters(w) + 1 && whole.starts_with(&**w)) && end > first + 1 {
                end = last.token;
            }
            // A number is one written word.
            while within(end) && (script[end].line, script[end].offset) == (script[end - 1].line, script[end - 1].offset) {
                end += 1;
            }
            let hits: f32 = part.iter().map(|p| p.fit).sum();
            let read: f32 = part.iter().map(|p| p.fit * p.tokens as f32).sum();
            let mut accuracy = (hits / (b - a) as f32).min(read / (end - first) as f32).min(1.0);
            // Of two that are alike, the one said word for word is meant: up to
            // two words that did not fit here may belong to it.
            let others = found.iter().map(|o| o.start).filter(|&w| w >= b).min().unwrap_or(words.len());
            let longest = if next.is_some() { b } else { others.min(b + 2) };
            if accuracy < 1.0 || longest > b {
                let exact = |n: usize| {
                    let same = |k: &usize| script[*k..].iter().zip(&words[a..a + n]).all(|(t, w)| t.word == *w);
                    let places = (0..(script.len() + 1).saturating_sub(n)).filter(|&k| is_sentence(script, k, k + n));
                    Some((n, places.filter(same).min_by_key(|k| k.abs_diff(first))?))
                };
                let tried = (b..=longest).rev().filter(|&to| to > b || accuracy < 1.0);
                if let Some((n, k)) = tried.map(|to| to - a).filter(|n| *n >= 3).find_map(exact) {
                    (first, end, b, accuracy) = (k, k + n, a + n, 1.0);
                }
            }
            parts.push((a, b, Reading { from: 0.0, to: 0.0, first, end, accuracy, sure: true }));
        }
    }
    // A sentence found in two pieces.
    parts.dedup_by(|next, part| {
        let one = part.1 == next.0 && part.2.end == next.2.first;
        let one = one && script[part.2.first].sentence == script[next.2.first].sentence;
        if one {
            (part.1, part.2.end) = (next.1, next.2.end);
            part.2.accuracy = part.2.accuracy.min(next.2.accuracy);
        }
        one
    });

    // What else was said in the same breath.
    let mut fit = vec![0.0; words.len()];
    found.iter().flat_map(|m| &m.pairs).for_each(|p| fit[p.word] = p.fit);
    let read_out = |parts: &[(usize, usize, Reading)], w: usize| parts.iter().any(|p| (p.0..p.1).contains(&w));
    let others = |parts: &[(usize, usize, Reading)]| {
        let mut runs: Vec<(usize, usize)> = Vec::new();
        for w in (0..words.len()).filter(|&w| !read_out(parts, w)) {
            match runs.last_mut().filter(|r| r.1 == w) {
                Some(run) => run.1 = w + 1,
                None => runs.push((w, w + 1)),
            }
        }
        runs
    };
    let excuses: Vec<(usize, usize)> = others(&parts).into_iter().filter(|r| is_excuse(&words[r.0..r.1])).collect();
    let ends = |w: usize| ends_sentence(&said[written[w]].text);
    for k in 0..parts.len() {
        let (a, b, _) = parts[k];
        // The sentence the speaker made of it.
        let begin = (0..a).rev().find(|&w| ends(w)).map_or(0, |w| w + 1);
        let end = (b - 1..words.len()).find(|&w| ends(w)).map_or(words.len(), |w| w + 1);
        let counts = |w: &usize| !excuses.iter().any(|e| (e.0..e.1).contains(w));
        let share = fit[begin..end].iter().sum::<f32>() / (begin..end).filter(counts).count().max(1) as f32;
        parts[k].2.sure = share >= SURE && parts[k].2.accuracy >= SURE;
        parts[k].2.accuracy = parts[k].2.accuracy.min(if parts[k].2.sure { 1.0 } else { share });
        // One or two words more were misheard, or belong to it.
        let free = |w: usize| counts(&w) && !read_out(&parts, w);
        let more = (a - begin <= 2 && (begin..a).all(free), end - b <= 2 && (b..end).all(free));
        if more.0 {
            let before = script[..parts[k].2.first].iter().rev().take(a - begin);
            parts[k].2.first -= before.take_while(|t| t.sentence == script[parts[k].2.first].sentence).count();
            parts[k].0 = begin;
        }
        parts[k].1 = if more.1 { end } else { b };
    }
    let mut readings: Vec<Reading> = Vec::new();
    for &(a, b, r) in &parts {
        readings.push(Reading { from: start(a), to: until(b).max(start(a)), ..r });
    }
    let aside = |(a, b): (usize, usize)| {
        let text: Vec<&str> = said[written[a]..=written[b - 1]].iter().map(|w| &*w.text).collect();
        Aside { from: start(a), to: until(b), text: text.join(" ") }
    };
    let mut rest: Vec<Aside> = others(&parts).into_iter().map(aside).collect();
    // The transcriber may repeat itself, place words wrongly in time, or give
    // up after a few. Nobody speaks that fast, or that slowly without a
    // pause: all that is sure then is that these lines are somewhere in here.
    let heard = words.iter().map(|w| letters(w)).sum::<usize>() as f64;
    if missed_most(heard, to - from) {
        return None;
    }
    let written = |r: &Reading| script[r.first..r.end].iter().map(|t| letters(&t.word)).sum::<usize>() as f64;
    let hurried = |letters: f64, from: f64, to: f64| letters > FASTEST * (to - from + 0.15);
    if hurried(heard, from, to) || readings.iter().any(|r| hurried(written(r), r.from, r.to)) {
        readings.iter_mut().for_each(|r| (r.from, r.to) = (from, to));
        rest.iter_mut().for_each(|a| (a.from, a.to) = (from, to));
    }
    // A remark may be the next line in other words, but does not lead away.
    let sure = readings.iter().any(|r| r.sure);
    let now = script.get(near).or(script.last())?.sentence;
    let read = || readings.iter().filter(|r| r.sure || !sure && (now..now + 2).contains(&script[r.first].sentence));
    let hits: f32 = found.iter().map(Match::hits).sum();
    let place = Place {
        from: read().map(|r| r.first).min()?,
        to: read().next_back()?.end,
        accuracy: (hits / words.len() as f32).min(1.0),
    };
    Some((place, readings, rest))
}

/// Something said that was not found in the script.
#[derive(Debug, Clone, PartialEq)]
pub struct Aside {
    pub from: f64,
    pub to: f64,
    pub text: String,
}

/// What among `asides` was an attempt at the line that `reading` reads, and
/// broke off too soon to be found on its own. At least `least` words tell.
pub fn attempts(script: &[Token], asides: &[Aside], reading: &Reading, least: usize) -> Vec<Reading> {
    let attempt = |a: &Aside| {
        let words = words(&a.text);
        if missed_most(words.iter().map(|w| letters(w)).sum::<usize>() as f64, a.to - a.from) {
            return None;
        }
        let count = begun(script, reading.first, &words).filter(|c| *c >= least)?;
        let end = reading.first + count;
        Some(Reading { from: a.from, to: a.to, first: reading.first, end, accuracy: 0.5, sure: true })
    };
    asides.iter().filter_map(attempt).collect()
}

/// So many seconds of other talk between two readings of a line are too much
/// for two tries.
const MUCH: f64 = 12.0;

/// Somebody wanted script line `line` once more at the moment `at`. `from` is
/// where the attempt began that is not wanted, if it was not understood.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Again {
    pub at: f64,
    pub line: usize,
    pub from: Option<f64>,
}

/// The stretches to drop so that each line is heard once. Of all ways to go
/// through `readings` in time while moving on in the script, the one that
/// covers most of it stays, the latest where several do: a fumbled line
/// gives way to its repeat, but a second take given up halfway does not
/// replace a complete first one. Lines read in another order stay too: only
/// what is heard in another try is dropped, with the excuses made between the
/// two. Everything else that was said stays: a fumble too many is quickly cut
/// by hand, but nobody notices a sentence that is gone.
pub fn superseded(script: &[Token], readings: &[Reading], asides: &[Aside], again: &[Again]) -> Vec<Span> {
    let all = readings;
    let readings = &settled(script, &all.iter().copied().filter(|r| r.sure).collect::<Vec<_>>());
    // An attempt that was not understood goes once its line is read after all.
    let on_line = |a: &Again, r: &Reading| r.from >= a.at - 0.15 && script[r.first].line == a.line;
    let given_up: Vec<(f64, &Again)> =
        again.iter().filter(|a| all.iter().any(|r| on_line(a, r))).filter_map(|a| Some((a.from?, a))).collect();
    let remarks = asides.iter().filter(|a| !is_excuse(&words(&a.text))).map(|a| (a.from, a.to));
    let kept: Vec<Span> = remarks
        .chain(all.iter().filter(|r| !r.sure).map(|r| (r.from, r.to)))
        .filter(|k| !given_up.iter().any(|(from, a)| k.0 >= from - 0.01 && k.1 <= a.at + 0.01))
        .collect();
    // Asked for once more, a later try wins however good the first one was.
    let later = |a: &Again, t: usize| {
        all.iter().any(|n| n.from >= a.at - 0.15 && (n.sure || n.accuracy >= 0.45) && (n.first..n.end).contains(&t))
    };
    let unwanted = |r: &Reading| {
        let mut asked = again.iter().filter(|a| r.from < a.at - 0.15 && script[r.first].line == a.line);
        asked.any(|a| (r.first..r.end).filter(|&t| later(a, t)).count() * 2 > r.end - r.first)
    };
    let unwanted: Vec<bool> = readings.iter().map(unwanted).collect();
    let mut stays = vec![false; readings.len()];
    let mut heard = vec![false; script.len()];
    loop {
        let news = |r: &Reading| heard[r.first..r.end].iter().filter(|h| !**h).count();
        let left: Vec<usize> = (0..readings.len())
            .filter(|&i| !stays[i] && !unwanted[i])
            .filter(|&i| news(&readings[i]) * 2 >= (readings[i].end - readings[i].first).clamp(1, 6))
            .collect();
        let path = best_path(readings, &left);
        if path.is_empty() {
            break;
        }
        for i in path {
            stays[i] = true;
            heard[readings[i].first..readings[i].end].fill(true);
        }
    }
    // The same sentence may stand in several places, and be meant for one
    // that was passed without a reading.
    let passed = readings.iter().map(|r| r.first).max().unwrap_or(0);
    for i in (0..readings.len()).rev().filter(|&i| !stays[i] && !unwanted[i]).collect::<Vec<_>>() {
        let said = &script[readings[i].first..readings[i].end];
        let whole = |k: &usize| {
            !heard[*k..k + said.len()].contains(&true)
                && is_sentence(script, *k, k + said.len())
                && script[*k..].iter().zip(said).all(|(a, b)| a.word == b.word)
        };
        if let Some(k) = (0..passed.min((script.len() + 1).saturating_sub(said.len()))).find(whole) {
            stays[i] = true;
            heard[k..k + said.len()].fill(true);
        }
    }

    // Two readings of a line are two tries when one comes right after the
    // other, or when the speaker goes on from there with the lines that
    // follow, as somebody does who starts over. A line or two said once more
    // on their own are a quote. And a try begins where the line does, or
    // where the other one began: its last words alone are said for effect.
    let starts = |t: usize| t == 0 || script[t - 1].sentence != script[t].sentence;
    let sentence = |r: &Reading| script[r.first].sentence;
    let goes_on = |a: &Reading, b: &Reading| {
        sentence(a) == sentence(b) || b.first >= a.end && (a.end..=b.first).filter(|&t| starts(t)).count() == 1
    };
    let runs: Vec<&[Reading]> = readings.chunk_by(goes_on).collect();
    let sentences = |run: &[Reading]| run.chunk_by(|a, b| sentence(a) == sentence(b)).count();
    let run_of: Vec<usize> = runs.iter().enumerate().flat_map(|(n, run)| run.iter().map(move |_| n)).collect();
    let starts_over = |n: usize| {
        let reached = |r: &[&[Reading]]| r.iter().flat_map(|run| run.iter()).map(|r| r.end).max().unwrap_or(0);
        let count = sentences(runs[n]);
        count >= 3 || count == 2 && reached(&runs[n..=n]) >= reached(&runs[..n])
    };
    let tries = |i: usize, k: usize| {
        let (a, b) = (i.min(k), i.max(k));
        let (from, to) = (readings[a].to, readings[b].from);
        let talk: f64 = kept.iter().map(|k| (k.1.min(to) - k.0.max(from)).max(0.0)).sum();
        let at_once = readings[a..b].iter().all(|n| sentence(n) == sentence(&readings[b])) && talk < MUCH;
        at_once || sentences(runs[run_of[a]]) >= 2 && starts_over(run_of[b])
    };
    for i in (0..readings.len()).rev().filter(|&i| !unwanted[i]) {
        let r = &readings[i];
        let others = (0..readings.len()).filter(|&k| k != i && stays[k] && tries(i, k));
        let others: Vec<&Reading> = others.map(|k| &readings[k]).collect();
        let news = (r.first..r.end).filter(|t| !others.iter().any(|o| (o.first..o.end).contains(t))).count();
        let begins = starts(r.first) || others.iter().any(|o| o.first.abs_diff(r.first) <= 1);
        stays[i] = stays[i] || !begins || news * 2 >= (r.end - r.first).clamp(1, 6);
    }

    // What shares its time with something that stays cannot go without it.
    for i in 0..readings.len() {
        let r = &readings[i];
        let shares = |s: Span| s.0 < r.to - 0.1 && r.from < s.1 - 0.1;
        let shared = |(k, s): (usize, &Reading)| stays[k] && shares((s.from, s.to));
        stays[i] = stays[i] || readings.iter().enumerate().any(shared) || kept.iter().any(|k| shares(*k));
    }

    // Whether there was silence in between, or no more than an excuse.
    let brief = |from: f64, to: f64| !kept.iter().any(|k| k.0 < to - 0.01 && k.1 > from + 0.01);
    let mut out: Vec<Span> = Vec::new();
    let mut i = 0;
    while i < readings.len() {
        let end = (i..readings.len()).find(|&k| stays[k]).unwrap_or(readings.len());
        // Readings to drop, with none between them that stays.
        if let Some(first) = readings[i..end].first() {
            let mut span = (first.from, first.to);
            // Said well just before, and once more to no avail.
            if let Some(last) = i.checked_sub(1).map(|k| &readings[k]) {
                let excuse = asides.iter().find(|a| a.from >= last.to - 0.01 && a.to <= first.from + 0.01);
                if last.first < first.end && first.first < last.end && brief(last.to, first.from) {
                    span.0 = excuse.map_or(first.from, |a| a.from);
                }
            }
            for pair in readings[i..end].windows(2) {
                let (r, next) = (&pair[0], &pair[1]);
                let silent = !asides.iter().any(|a| a.from >= r.to - 0.01 && a.to <= next.from + 0.01);
                // An excuse leads to another try, not to another line.
                if !brief(r.to, next.from) || !silent && next.first >= r.end {
                    out.push(std::mem::replace(&mut span, (next.from, next.to)));
                }
                span.1 = next.to;
            }
            // Said again right after, or from further back.
            let next = readings.get(end).filter(|n| n.first <= readings[end - 1].first);
            span.1 = next.filter(|n| brief(span.1, n.from)).map_or(span.1, |n| n.from);
            out.push(span);
        }
        i = end + 1;
    }
    out.extend(given_up.iter().map(|&(from, a)| {
        let next = all.iter().find(|r| r.from >= a.at - 0.15).filter(|r| on_line(a, r) && brief(a.at, r.from));
        (from, next.map_or(a.at, |n| n.from))
    }));
    out
}

/// The same readings, with those moved that began a line whose first words
/// stand elsewhere too: "It asks me what..." belongs to the line read next.
fn settled(script: &[Token], readings: &[Reading]) -> Vec<Reading> {
    let mut out = readings.to_vec();
    for i in (1..out.len()).rev() {
        let (r, next) = (out[i - 1], out[i].first);
        let count = r.end - r.first;
        let open = script.get(r.end).is_some_and(|t| t.sentence == script[r.end - 1].sentence);
        let same = |(a, b): (&Token, &Token)| a.word == b.word;
        if r.first != next && open && next + count < script.len() && script[r.first..r.end].iter().zip(&script[next..]).all(same) {
            (out[i - 1].first, out[i - 1].end) = (next, next + count);
        }
    }
    out
}

/// The way through the readings `among` that covers most of the script.
fn best_path(readings: &[Reading], among: &[usize]) -> Vec<usize> {
    let count = readings.len().max(1) as f32;
    let worth = |tokens: usize, i: usize| {
        // Above this, differences are the transcriber's.
        let clean = if readings[i].accuracy >= 0.8 { 1.0 } else { readings[i].accuracy };
        tokens as f32 * clean * (1.0 + 0.02 * (i + 1) as f32 / count)
    };
    // The best path that ends with each reading, and the reading before it.
    let mut best: Vec<(f32, Option<usize>)> = Vec::with_capacity(among.len());
    for (k, &i) in among.iter().enumerate() {
        let r = &readings[i];
        let alone = (worth(r.end - r.first, i), None);
        let before = among[..k].iter().map(|&j| &readings[j]).enumerate();
        let after = before.filter(|(_, p)| r.first > p.first && r.end > p.end).map(|(j, p)| {
            // Words heard twice are a flaw, but a smaller one than words lost.
            let twice = p.end.saturating_sub(r.first);
            (best[j].0 + worth(r.end - r.first - twice, i) - 0.5 * twice as f32, Some(j))
        });
        best.push(after.fold(alone, |a, b| if b.0 >= a.0 { b } else { a }));
    }
    let mut path = Vec::new();
    let mut at = (0..among.len()).max_by(|&a, &b| best[a].0.total_cmp(&best[b].0));
    while let Some(k) = at {
        path.push(among[k]);
        at = best[k].1;
    }
    path
}

/// Names in a script, to have them spelled right. Only names: a transcriber
/// that knows the whole text hears it even where something else was said.
pub fn names(script: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for line in script.lines().filter(|l| cue(l).is_none()) {
        let mut starts = true;
        for piece in line.split_whitespace() {
            let word = piece.trim_matches(|c: char| !c.is_alphanumeric());
            let mut chars = word.chars();
            let first_upper = chars.next().is_some_and(char::is_uppercase);
            let inner_upper = chars.any(char::is_uppercase);
            let pronoun = word == "I" || word.starts_with("I'") || word.starts_with("I’");
            if (inner_upper || first_upper && !starts) && !pronoun && !out.contains(&word) {
                out.push(word);
            }
            starts = piece.ends_with(['.', '!', '?', ':', '"', '”']);
        }
    }
    out.truncate(40);
    if out.is_empty() { String::new() } else { format!("{}.", out.join(", ")) }
}

/// The word that asks to say the line again, on its own or after the fumbled
/// line: "retake". In one go with other words it is part of what is said, as
/// in "sharp enough to cut that".
pub fn retake_command(said: &[Word]) -> Option<usize> {
    const COMMANDS: [&[&str]; 4] = [&["retake"], &["re", "take"], &["cut", "that"], &["scratch", "that"]];
    let (words, written): (Vec<String>, Vec<usize>) =
        said.iter().enumerate().flat_map(|(i, w)| spoken(&w.text).into_iter().map(move |s| (s, i))).unzip();
    let command = COMMANDS.iter().find(|c| words.iter().rev().take(c.len()).eq(c.iter().rev()))?;
    let (before, k) = (&words[..words.len() - command.len()], written[words.len() - command.len()]);
    let apart = |last: usize| said[k].from - said[last].to >= 0.3 || ends_sentence(&said[last].text);
    // "Okay, cut that.", "So today, uh, scratch that!"
    (k == 0 || apart(k - 1) || is_excuse(before) || is_excuse(&before[before.len() - 1..])).then_some(k)
}

/// Whether nothing was said but such a command, or an excuse.
pub fn is_only_excuse(text: &str) -> bool {
    is_excuse(&words(text))
}

/// Whether the script itself says what sounds like a command, the words of
/// `said` from `command` on: they were just read, or come next.
pub fn is_in_script(script: &[Token], said: &[Word], command: usize, read: Option<&Reading>, next: usize) -> bool {
    let end = said.last().map_or(0.0, |w| w.from);
    let says = |from: Option<usize>, said: &[Word]| {
        let words: Vec<String> = said.iter().flat_map(|w| spoken(&w.text)).collect();
        let here = from.and_then(|f| script.get(f..f + words.len()));
        here.is_some_and(|t| t.iter().zip(&words).all(|(t, w)| t.word == *w))
    };
    let command = &said[command..];
    let count = command.iter().flat_map(|w| spoken(&w.text)).count();
    read.filter(|r| r.to > end).is_some_and(|r| says(r.end.checked_sub(count), command)) || says(Some(next), said)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = "[camera]\nEvery AI app builder starts writing code the second you hit enter.\n\
        That's exactly why my side projects fall apart in week two.\n\nSo today I'm trying one that makes me plan first.\n\n\
        [split]\nThis is Modalio.\nI'll give it one real idea.\nShops near me still write down who owes them money in a notebook.\n";

    fn line_after(script: &[Token], place: Place) -> usize {
        script[place.to - 1].line
    }

    /// `text` as someone says it from second `from` on, 0.4 s a word.
    fn say(text: &str, from: f64) -> (Vec<Word>, Span) {
        let at = |i: usize| from + i as f64 * 0.4;
        let words = text.split(' ').enumerate().map(|(i, w)| Word { from: at(i), to: at(i) + 0.3, text: w.into() });
        let words: Vec<Word> = words.collect();
        let to = words[words.len() - 1].to;
        (words, (from, to))
    }

    fn locate(script: &[Token], said: &str, near: usize) -> Option<Place> {
        let (words, span) = say(said, 0.0);
        read(script, &words, span, near).map(|r| r.0)
    }

    #[test]
    fn a_line_is_found_despite_slips() {
        let script = tokens(SCRIPT);
        // Cues are not read out.
        assert!(script.iter().all(|t| t.line != 0 && t.line != 6));
        let place = locate(&script, "That is exactly why my site projects fall apart in week 2.", 12).unwrap();
        assert_eq!(line_after(&script, place), 2);
        assert_eq!(script[place.from].line, 2);
        assert!(place.accuracy > 0.6, "{place:?}");
        let place = locate(&script, "Chops near me still write down who owes them money in a notebook.", 30).unwrap();
        assert_eq!((line_after(&script, place), place.to), (9, script.len()));
        // A name the transcriber does not know, in one word or in two.
        for name in ["Modalio", "Mode Alio", "Nodalio", "Mod alio"] {
            let place = locate(&script, &format!("This is {name}."), 33).unwrap_or_else(|| panic!("{name}"));
            assert_eq!((place.from, place.to), (33, 36), "{name}");
        }
        let script = tokens("Stop using it. Try Obsidian. It is free.");
        for name in ["Triobcidian.", "Tri- Obsidian.", "Try Obsidian."] {
            let place = locate(&script, name, 3).unwrap_or_else(|| panic!("{name}"));
            assert_eq!((place.from, place.to), (3, 5), "{name}");
        }
        // The first word of the next line is no part of this one's last.
        let script = tokens("Last week I shipped search. It was slow.");
        assert_eq!(locate(&script, "Last week I shipped search.", 0).unwrap().to, 5);
    }

    #[test]
    fn numbers_match_however_they_are_written() {
        for (written, said) in [
            ("It costs $29 a month.", "It costs twenty-nine dollars a month."),
            ("I imported 2,400 notes in twelve seconds.", "I imported 2400 notes in 12 seconds."),
            ("Version 3.5 is 40% faster.", "version three point five is forty percent faster"),
            ("Runs on GPT-4 in week two.", "runs on gpt 4 in week 2"),
        ] {
            let script = tokens(written);
            let place = locate(&script, said, 0).unwrap_or_else(|| panic!("{said}"));
            assert_eq!((place.from, place.to, place.accuracy), (0, script.len(), 1.0), "{said}: {script:?}");
        }
        assert_eq!(number(1_002_030).join(" "), "one million two thousand thirty");
        // Every word of a number stands where the number does.
        assert!(tokens("Only $29").iter().skip(1).all(|t| t.offset == 5));
    }

    #[test]
    fn a_line_said_again_moves_back() {
        let script = tokens(SCRIPT);
        let end = script.len();
        let place = locate(&script, "So today I'm trying one that makes me plan first", end).unwrap();
        assert_eq!((script[place.from].line, line_after(&script, place)), (4, 4));
        // From the top, long after it was left behind.
        let long = format!("{SCRIPT}{}", (0..300).map(|i| format!("word{} ", i * 7)).collect::<String>());
        let script = tokens(&long);
        let place = locate(&script, "Every AI app builder starts writing code the second you hit enter.", script.len()).unwrap();
        assert_eq!((place.from, place.to), (0, 12));
        assert_eq!(locate(&script, "I'll plan the money", script.len()), None, "a few words are not enough for that");
    }

    #[test]
    fn other_talk_is_not_the_script() {
        let script = tokens(SCRIPT);
        assert_eq!(locate(&script, "wait, let me get some water, sorry", 12), None);
        assert_eq!(locate(&script, "And honestly, I did not expect that.", 12), None);
        assert_eq!(locate(&script, "the", 0), None);
        assert_eq!(read(&script, &[], (0.0, 1.0), 0), None);
        assert_eq!(locate(&[], "anything at all here", 0), None);
    }

    #[test]
    fn tokens_know_where_they_stand() {
        let script = tokens("Hé, (you) there");
        assert_eq!(script.iter().map(|t| (t.word.as_str(), t.offset)).collect::<Vec<_>>(), vec![("hé", 0), ("you", 4), ("there", 10)]);
    }

    #[test]
    fn retake_commands() {
        let command = |text: &str| retake_command(&say(text, 0.0).0);
        assert_eq!(command("Retake."), Some(0));
        assert_eq!(command("Okay, cut that."), Some(1));
        assert_eq!(command("Hold on, let me do that again, cut that."), Some(7));
        assert_eq!(command("So today I am trying, uh, scratch that!"), Some(6));
        assert_eq!(command("So today I am trying. Retake."), Some(5));
        // Said as part of a line, it is no command.
        assert_eq!(command("You can cut that cost in half"), None);
        assert_eq!(command("If you fumble a line, just say retake."), None);
        assert_eq!(command("These scissors are sharp enough to cut that."), None);
        assert_eq!(command("take"), None);
        // After a pause it is one.
        let (mut words, _) = say("This one makes me plan retake", 0.0);
        (words[5].from, words[5].to) = (3.0, 3.4);
        assert_eq!(retake_command(&words), Some(5));
    }

    #[test]
    fn a_command_that_stands_in_the_script_is_none() {
        let script = tokens("If you fumble a line, just say retake.\nThen go on.\nRetake it as often as you like.");
        let says = |text: &str, next: usize| {
            let (words, span) = say(text, 0.0);
            let command = retake_command(&words).unwrap_or(words.len() - 1);
            let read = read(&script, &words, span, next);
            is_in_script(&script, &words, command, read.as_ref().and_then(|r| r.1.last()), next)
        };
        assert!(says("If you fumble a line, just say retake.", 0));
        // After a pause before the last word, and at the beginning of a line.
        assert!(says("Retake.", 7) && says("Retake.", 11));
        // Here it is one.
        assert!(!says("If you fumble a, retake.", 0) && !says("Retake.", 3));
        assert!(!says("If you fumble a line, just say retake. Retake.", 0));
    }

    fn reading(from: f64, first: usize, end: usize, accuracy: f32) -> Reading {
        Reading { from, to: from + 1.0, first, end, accuracy, sure: true }
    }

    /// A script of `count` different words, ten to a line.
    fn lines(count: usize) -> Vec<Token> {
        tokens(&(0..count).map(|i| format!("w{}x{}", "abcdefghij".chars().nth(i % 10).unwrap(), "klmnopqrst".chars().nth(i / 10).unwrap()) + if i % 10 == 9 { "\n" } else { " " }).collect::<String>())
    }

    fn dropped(readings: &[Reading]) -> Vec<Span> {
        superseded(&lines(60), readings, &[], &[])
    }

    #[test]
    fn a_line_said_again_replaces_the_fumbled_one() {
        // Line one, line two broken off, line two again, line three.
        let r = [reading(0.0, 0, 10, 1.0), reading(3.0, 10, 14, 0.7), reading(6.0, 10, 20, 1.0), reading(9.0, 20, 25, 1.0)];
        assert_eq!(dropped(&r), vec![(3.0, 6.0)]);
        // Twice in full: the later one stays.
        let r = [reading(0.0, 0, 10, 1.0), reading(3.0, 0, 10, 0.9)];
        assert_eq!(dropped(&r), vec![(0.0, 3.0)]);
        // Unless that is the one that went wrong. What is said after it has
        // nothing to do with it.
        let r = [reading(0.0, 0, 10, 1.0), reading(3.0, 0, 10, 0.6)];
        assert_eq!(dropped(&r), vec![(3.0, 4.0)]);
        // Nothing was repeated.
        let r = [reading(0.0, 0, 10, 1.0), reading(3.0, 10, 20, 0.6), reading(6.0, 30, 40, 1.0)];
        assert!(dropped(&r).is_empty());
        assert!(dropped(&[]).is_empty());
    }

    #[test]
    fn a_second_take_given_up_halfway_does_not_eat_the_first() {
        let mut r: Vec<Reading> = (0..5).map(|i| reading(i as f64 * 2.0, i * 10, i * 10 + 10, 1.0)).collect();
        // Two lines may as well be a quote.
        r.extend((0..2).map(|i| reading(20.0 + i as f64 * 2.0, i * 10, i * 10 + 10, 1.0)));
        assert_eq!(dropped(&r), vec![]);
        r.push(reading(24.0, 20, 30, 1.0));
        assert_eq!(dropped(&r), vec![(20.0, 25.0)]);
        // Once it is complete it takes over.
        r.extend((3..5).map(|i| reading(20.0 + i as f64 * 2.0, i * 10, i * 10 + 10, 1.0)));
        assert_eq!(dropped(&r), vec![(0.0, 20.0)]);
    }

    #[test]
    fn words_are_never_lost_to_an_overlap() {
        // Picked up in the middle of the line: both parts are needed.
        let r = [reading(0.0, 0, 8, 0.8), reading(3.0, 5, 12, 1.0)];
        assert!(dropped(&r).is_empty(), "{:?}", dropped(&r));
    }

    #[test]
    fn lines_read_in_another_order_all_stay() {
        // The third line, the second twice, the fourth.
        let r = [
            reading(0.0, 0, 10, 1.0),
            reading(3.0, 20, 30, 1.0),
            reading(6.0, 10, 17, 1.0),
            reading(9.0, 10, 20, 1.0),
            reading(12.0, 30, 40, 1.0),
        ];
        assert_eq!(dropped(&r), vec![(6.0, 9.0)]);
    }

    /// Drops as `(from, to)` for lines that begin at these times.
    #[test]
    fn what_the_transcriber_cannot_have_heard_right_cuts_nothing() {
        let script = tokens(SCRIPT);
        let twice = "So today I'm trying one that So today I'm trying one that makes me plan first.";
        let cuts = |words: &[Word], span| superseded(&script, &read(&script, words, span, 20).unwrap().1, &[], &[]);
        let (mut words, span) = say(twice, 10.0);
        assert_eq!(cuts(&words, span), vec![(10.0, 12.4)]);
        // All of the second try placed at the very end.
        words[6..].iter_mut().for_each(|w| (w.from, w.to) = (span.1, span.1));
        assert_eq!(cuts(&words, span), vec![]);
        // Said once, written down three times.
        let (mut words, _) = say(&["This is Modalio."; 3].join(" "), 0.0);
        words.iter_mut().for_each(|w| (w.from, w.to) = (w.from / 3.0, w.to / 3.0));
        assert_eq!(cuts(&words, (0.0, 1.2)), vec![]);
        // Two words for four seconds of speech: the rest was not understood.
        assert!(read(&script, &say("So today", 0.0).0, (0.0, 4.0), 20).is_none());
        assert!(read(&script, &say("So today", 0.0).0, (0.0, 0.7), 20).is_some());
        let line = read(&script, &say("So today I'm trying one that makes me", 5.0).0, (5.0, 8.1), 20).unwrap().1;
        let aside = |to: f64| [Aside { from: 0.0, to, text: "So today".into() }];
        assert_eq!(attempts(&script, &aside(4.0), &line[0], 1).len(), 0);
        assert_eq!(attempts(&script, &aside(0.8), &line[0], 1).len(), 1);
    }

    fn take(script: &str, said: &[(&str, f64)]) -> Vec<Span> {
        let script = tokens(script);
        let (mut readings, mut asides, mut near) = (Vec::new(), Vec::<Aside>::new(), 0);
        for (text, from) in said {
            let (words, (from, to)) = say(text, *from);
            match read(&script, &words, (from, to), near) {
                Some((place, read, rest)) => {
                    let attempts = attempts(&script, &asides, &read[0], 1);
                    asides.retain(|a| !attempts.iter().any(|r| r.from == a.from));
                    readings.extend(attempts);
                    readings.extend(read);
                    asides.extend(rest);
                    near = place.to;
                }
                None => {
                    let aside = [Aside { from, to, text: text.to_string() }];
                    let again = readings.last().map(|r| attempts(&script, &aside, r, 2)).unwrap_or_default();
                    asides.extend(aside.into_iter().filter(|_| again.is_empty()));
                    readings.extend(again);
                }
            }
        }
        readings.sort_by(|a: &Reading, b| a.from.total_cmp(&b.from));
        superseded(&script, &readings, &asides, &[])
    }

    const PRICES: &str = "This one costs $29.\nYou pay once.\nIt runs on your laptop.\nYou pay once.\nYou pay once, and that's it.";

    #[test]
    fn remarks_beside_the_script_stay() {
        // After a second try that was no better, and after the last line.
        let said = [("This one costs $29.", 0.0), ("This one costs", 4.0), ("Let me show you what I mean.", 8.0), ("You pay once.", 14.0)];
        assert_eq!(take(PRICES, &said), vec![(4.0, 5.1)]);
        let said = [("It runs on your laptop.", 0.0), ("It runs on", 4.0), ("Thanks for watching, see you next week.", 8.0)];
        assert_eq!(take(PRICES, &said), vec![(4.0, 5.1)]);
        // Between a second try that was no better and a line broken off.
        let said = [
            ("This one costs $29.", 0.0),
            ("This one costs", 4.0),
            ("Let me show you what I mean.", 8.0),
            ("You", 13.0),
            ("You pay once.", 15.0),
        ];
        assert_eq!(take(PRICES, &said), vec![(4.0, 5.1), (13.0, 15.0)]);
        let said = [("You pay once.", 0.0), ("You pay one.", 3.0), ("It runs on your laptop.", 8.0)];
        assert_eq!(take(PRICES, &said).len(), 1, "given up after two words");
        // The second try broke off inside its last word.
        let said = [("This is Modalio.", 0.0), ("This is Modal.", 3.0), ("I'll give it one real idea.", 6.0)];
        assert_eq!(take(SCRIPT, &said), vec![(3.0, 4.1)]);
        // An excuse goes with the fumble; a story does not.
        let said = [("This one costs", 0.0), ("Sorry, once more.", 4.0), ("This one costs $29.", 8.0)];
        assert_eq!(take(PRICES, &said), vec![(0.0, 8.0)]);
        let story = "I was going to say something else here because last year everybody asked me why it is not free at all";
        let said = [("This one costs", 0.0), (story, 4.0), ("This one costs $29.", 16.0)];
        assert_eq!(take(PRICES, &said), vec![(0.0, 1.1)]);
    }

    #[test]
    fn a_line_broken_off_after_a_word_or_two_is_found() {
        for (tried, line) in [
            ("You pay one.", "You pay once."),
            ("This one caught.", "This one costs $29."),
            ("You pay... sorry, let me do that again.", "You pay once."),
            ("It", "It runs on your laptop."),
        ] {
            assert_eq!(take(PRICES, &[(tried, 0.0), (line, 6.0)]), vec![(0.0, 6.0)], "{tried}");
        }
        // Something else that begins alike.
        for other in ["You know what I mean.", "This is great.", "It gets better."] {
            assert_eq!(take(PRICES, &[(other, 0.0), ("You pay once.", 6.0), ("It runs on your laptop.", 9.0)]), vec![], "{other}");
        }
    }

    #[test]
    fn a_line_that_stands_twice_may_be_read_twice() {
        let said = [
            ("You pay once.", 0.0),
            ("It runs on your laptop.", 3.0),
            ("You pay once.", 6.0),
            ("You pay once, and that's it.", 9.0),
        ];
        assert_eq!(take(PRICES, &said), vec![]);
        // Read once too often.
        let said = [("You pay once.", 0.0), ("You pay once.", 2.0), ("It runs on your laptop.", 4.0), ("You pay once.", 7.0), ("You pay once.", 9.0)];
        assert_eq!(take(PRICES, &said).len(), 1, "{:?}", take(PRICES, &said));
    }

    #[test]
    fn several_lines_in_one_breath_are_told_apart() {
        let script = tokens("This is Modalio.\nI'll give it one real idea. It asks me who it is for.");
        let (words, span) = say("This is Modalio. I'll give it one real idea. It asks me who it is for.", 10.0);
        let (place, lines, _) = read(&script, &words, span, 0).unwrap();
        assert_eq!((place.from, place.to), (0, script.len()));
        // By sentence, not only by line.
        assert_eq!(lines.iter().map(|r| (r.first, r.end)).collect::<Vec<_>>(), [(0, 3), (3, 9), (9, 16)], "{lines:?}");
        assert!((lines[1].from - 11.2).abs() < 0.01 && lines[1].to == lines[2].from && lines[2].to == span.1, "{lines:?}");
        // Begun again without a pause.
        let (words, span) = say("I'll give it, I'll give it one real idea.", 10.0);
        let (place, lines, _) = read(&script, &words, span, 0).unwrap();
        assert_eq!(lines.iter().map(|r| (r.first, r.end)).collect::<Vec<_>>(), [(3, 6), (3, 9)], "{lines:?}");
        assert!((lines[1].from - 11.2).abs() < 0.01 && place.to == 9, "{lines:?}");
        // A sentence that is left out was not read.
        let (words, span) = say("Modalio I'll give it one real idea.", 10.0);
        let (_, lines, _) = read(&script, &words, span, 0).unwrap();
        assert_eq!(lines.iter().map(|r| (r.first, r.end)).collect::<Vec<_>>(), [(2, 3), (3, 9)], "{lines:?}");
        let (words, span) = say("I'll give it one real idea. I just say yes.", 10.0);
        let more = tokens("I'll give it one real idea. It is free. I just say yes.");
        let (_, lines, _) = read(&more, &words, span, 0).unwrap();
        assert_eq!(lines.iter().map(|r| (r.first, r.end)).collect::<Vec<_>>(), [(0, 6), (9, 13)], "{lines:?}");
        // One of two that are alike, twice in one breath.
        let alike = tokens("Then it writes the plan. Then it writes the code. I say yes.");
        let (words, span) = say("Then it writes the code. Then it writes the code.", 10.0);
        let (_, lines, _) = read(&alike, &words, span, 5).unwrap();
        assert_eq!(lines.iter().map(|r| (r.first, r.end)).collect::<Vec<_>>(), [(5, 10), (5, 10)], "{lines:?}");
        let (words, span) = say("Then it writes the code. Then it writes the plan.", 10.0);
        let (_, lines, _) = read(&alike, &words, span, 5).unwrap();
        assert_eq!(lines.iter().map(|r| (r.first, r.end)).collect::<Vec<_>>(), [(5, 10), (0, 5)], "{lines:?}");
        // In another order, and with something in between.
        let (words, span) = say("I'll give it one real idea. Well, honestly, this is Modalio.", 10.0);
        let (place, lines, _) = read(&script, &words, span, 0).unwrap();
        assert_eq!(lines.iter().map(|r| (r.first, r.end)).collect::<Vec<_>>(), [(3, 9), (0, 3)], "{lines:?}");
        assert!(lines.iter().all(|r| r.accuracy == 1.0) && place.to == 3, "{lines:?}");
    }

    #[test]
    fn names_are_found_but_not_sentences() {
        let script = "[split]\nThis is Modalio. So I'm trying it.\nThen Ravi sends a WhatsApp reminder.\n";
        assert_eq!(names(script), "Modalio, Ravi, WhatsApp.");
        assert_eq!(names("Just a line.\nAnother one."), "");
    }

    #[test]
    fn slips_are_one_letter_in_words_long_enough() {
        for (a, b, same) in [("side", "site", true), ("shops", "chops", true), ("week", "weeks", true), ("one", "once", false), ("to", "two", false), ("plan", "code", false)] {
            assert_eq!(alike(a, b), same, "{a} {b}");
        }
    }
}
