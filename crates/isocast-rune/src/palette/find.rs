//! Matching what people type: word starts, initials, words other apps use,
//! and slips of the finger. Higher is better; nothing means no match.
use std::collections::HashMap;

/// One item's words, folded once into buffers every item shares.
#[derive(Default)]
struct Words {
    text: Vec<char>,
    ends: Vec<usize>,
}

impl Words {
    fn read(&mut self, text: &str) {
        self.text.clear();
        self.ends.clear();
        let mut start = 0;
        let mut before = None;
        for c in text.chars() {
            // "don’t" is one word.
            if matches!(c, '\'' | '’') {
                continue;
            }
            if c.is_ascii_lowercase() && before.is_some_and(|b: char| b.is_ascii_alphabetic()) {
                before = Some(c);
                self.text.push(c);
                continue;
            }
            let word = c.is_alphanumeric();
            // "Scene2" and "FaceCam" are two words each.
            let turns = before.is_some_and(|b: char| {
                b.is_numeric() != c.is_numeric() || (b.is_lowercase() && c.is_uppercase())
            });
            if (!word || turns) && self.text.len() > start {
                self.ends.push(self.text.len());
                start = self.text.len();
            }
            before = word.then_some(c);
            if word {
                self.text.extend(c.to_lowercase().map(plain));
            }
        }
        if self.text.len() > start {
            self.ends.push(self.text.len());
        }
    }

    fn len(&self) -> usize {
        self.ends.len()
    }

    fn word(&self, at: usize) -> &[char] {
        let start = if at == 0 { 0 } else { self.ends[at - 1] };
        &self.text[start..self.ends[at]]
    }

    fn iter(&self) -> impl Iterator<Item = &[char]> {
        (0..self.len()).map(|at| self.word(at))
    }

    /// Where the words of `query` start in these, the last one unfinished.
    fn phrase(&self, query: &Self) -> Option<usize> {
        (0..self.len()).find(|&from| self.goes_on(from, query))
    }

    fn goes_on(&self, from: usize, query: &Self) -> bool {
        let last = query.len().saturating_sub(1);
        query.len() > 0
            && from + query.len() <= self.len()
            && query.iter().enumerate().all(|(i, typed)| {
                let word = self.word(from + i);
                if i == last {
                    word.starts_with(typed)
                } else {
                    word == typed
                }
            })
    }

    /// `query` starts the name that begins at word `from`, or is its
    /// initials: "br" and "brb" are Be Right Back.
    fn named(&self, from: usize, query: &Self) -> bool {
        self.goes_on(from, query)
            || from < self.len()
                && query.len() == 1
                && starts(query.word(0), self, from, &mut { TRIES }) == Some(0)
    }
}

/// A letter without its accent.
fn plain(c: char) -> char {
    match c {
        'à'..='å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'č' => 'c',
        'ď' | 'đ' => 'd',
        'è'..='ë' | 'ē' | 'ė' | 'ę' | 'ě' => 'e',
        'ğ' => 'g',
        'ì'..='ï' | 'ī' | 'į' | 'ı' => 'i',
        'ł' => 'l',
        'ñ' | 'ń' | 'ň' => 'n',
        'ò'..='ö' | 'ø' | 'ō' | 'ő' => 'o',
        'ř' => 'r',
        'ś' | 'š' | 'ş' | 'ș' => 's',
        'ť' | 'ţ' | 'ț' => 't',
        'ù'..='ü' | 'ū' | 'ů' | 'ű' => 'u',
        'ý' | 'ÿ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        _ => c,
    }
}

/// How a word was found. A slip only counts when nothing was typed right.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum How {
    #[default]
    Slip,
    Right,
}

#[derive(Clone, Copy, Default)]
struct Hit {
    points: i32,
    how: How,
}

const MISS: Hit = Hit {
    points: 0,
    how: How::Slip,
};

const fn right(points: i32) -> Hit {
    Hit {
        points,
        how: How::Right,
    }
}

const fn slip(points: i32) -> Hit {
    Hit {
        points,
        how: How::Slip,
    }
}

impl Hit {
    fn or(self, other: Self) -> Self {
        if other.points > self.points {
            other
        } else {
            self
        }
    }
}

pub struct Score {
    pub points: i32,
    pub how: How,
    /// It was asked for by name, not come across.
    pub asked: bool,
    /// It is about a scene or source whose own name starts like this.
    pub named: bool,
    /// The first word of its name was typed, and not as part of that name.
    pub verb: bool,
    /// How many words its name has.
    pub length: usize,
}

/// What a name that starts with the letters typed gets.
pub const START: i32 = 85 + 40;

/// What was typed, and how well the few lists of other words and places that
/// so many items share answer it.
#[derive(Default)]
pub struct Query {
    words: Words,
    /// The item being read.
    item: Words,
    also: HashMap<*const [&'static str], Shared>,
    places: HashMap<String, [Hit; MOST]>,
}

/// Longer questions than this find nothing.
const MOST: usize = 8;

#[derive(Clone, Copy)]
struct Shared {
    hits: [Hit; MOST],
    bonus: i32,
    asked: bool,
}

impl Query {
    pub fn new(text: &str) -> Self {
        let mut query = Self::default();
        query.words.read(text);
        query
    }

    pub fn is_empty(&self) -> bool {
        self.words.len() == 0
    }

    pub fn one_word(&self) -> bool {
        self.words.len() == 1
    }

    /// How well an item answers it: by its name, by other words people use
    /// for it, and by where it lives. Every word typed must be found. `own`
    /// is the word of `name` where what it is about begins.
    pub fn score(
        &mut self,
        name: &str,
        own: Option<usize>,
        also: &'static [&'static str],
        place: &str,
    ) -> Option<Score> {
        let typed = self.words.len();
        if typed > MOST {
            return None;
        }
        self.item.read(name);
        let name = &self.item;
        let mut hits = [MISS; MOST];
        for (hit, word) in hits.iter_mut().zip(self.words.iter()) {
            *hit = in_name(word, name);
        }
        let mut bonus = match name.phrase(&self.words) {
            // All of the name, or all of what the verb is about.
            Some(from @ 0..=3) if from + typed == name.len() => {
                // "mu" is as much Mute Mic as it is Unmute Music.
                let finished = self.words.iter().last() == name.iter().last();
                if finished { 45 } else { 40 }
            }
            Some(0) => 40,
            Some(_) => 25,
            None => 0,
        };
        let length = name.len();
        let named = own.is_some_and(|from| name.named(from, &self.words));
        let verb = !named && length > 0 && self.words.iter().any(|word| word == name.word(0));
        let mut asked = asks(&self.words, name);

        if !also.is_empty() {
            let words = &self.words;
            let shared = self.also.entry(std::ptr::from_ref(also));
            let shared = shared.or_insert_with(|| other_words(words, also));
            for (hit, other) in hits.iter_mut().zip(shared.hits) {
                *hit = hit.or(other);
            }
            bonus = bonus.max(shared.bonus);
            asked |= shared.asked;
        }
        let missed = |hits: &[Hit]| hits[..typed].iter().any(|hit| hit.points == 0);
        if missed(&hits) {
            if !self.places.contains_key(place) {
                self.item.read(place);
                let mut here = [MISS; MOST];
                for (hit, word) in here.iter_mut().zip(self.words.iter()) {
                    *hit = in_words(word, &self.item, [right(40), right(35), MISS]);
                }
                self.places.insert(place.to_owned(), here);
            }
            for (hit, other) in hits.iter_mut().zip(self.places[place]) {
                *hit = hit.or(other);
            }
        }
        if missed(&hits) {
            return None;
        }
        let hits = &hits[..typed];
        let points: i32 = hits.iter().map(|hit| hit.points).sum();
        Some(Score {
            points: points / typed as i32 + bonus,
            how: hits.iter().map(|hit| hit.how).min().unwrap_or_default(),
            asked,
            named,
            verb,
            length,
        })
    }
}

fn other_words(typed: &Words, also: &[&str]) -> Shared {
    let mut shared = Shared {
        hits: [MISS; MOST],
        bonus: i32::MIN,
        asked: false,
    };
    let mut words = Words::default();
    for phrase in also {
        words.read(phrase);
        for (hit, word) in shared.hits.iter_mut().zip(typed.iter()) {
            *hit = hit.or(in_words(word, &words, [right(75), right(62), slip(22)]));
        }
        if words.phrase(typed) == Some(0) {
            let whole = words.text == typed.text;
            shared.bonus = shared.bonus.max(if whole { 40 } else { 20 });
            shared.asked |= asks(typed, &words);
        }
    }
    shared
}

/// One word asks for a thing only when it is all of its name.
fn asks(typed: &Words, name: &Words) -> bool {
    name.text == typed.text || (typed.len() > 1 && name.phrase(typed) == Some(0))
}

/// `scores`: the whole word, its start, a slip.
fn in_words(typed: &[char], words: &Words, scores: [Hit; 3]) -> Hit {
    let [whole, start, slip] = scores;
    words
        .iter()
        .map(|word| {
            if word == typed {
                whole
            } else if word.starts_with(typed) {
                start
            } else if slip.points > 0 && slipped(typed, word) {
                slip
            } else {
                MISS
            }
        })
        .fold(MISS, Hit::or)
}

fn in_name(typed: &[char], words: &Words) -> Hit {
    let found = in_words(typed, words, [right(100), right(85), MISS]);
    if found.points > 0 {
        return found;
    }
    if typed.len() >= 2 {
        // "sr" is Start Recording, "strec" too.
        let mut tries = TRIES;
        let starts = |at| starts(typed, words, at, &mut tries);
        if let Some(skipped) = (0..words.len()).find_map(starts) {
            return right(70 - 4 * skipped.min(5) as i32);
        }
        let inside = |word: &[char]| {
            // The rate in Bitrate, not the cover in Recovery. Words that
            // aren't spaced apart can be found anywhere.
            let found = if typed[0].is_ascii() {
                typed.len() >= 3 && word.ends_with(typed)
            } else {
                word.windows(typed.len()).any(|part| part == typed)
            };
            found
                // Mute isn't Unmute.
                && !word.strip_prefix(&['u', 'n']).is_some_and(|rest| rest.starts_with(typed))
        };
        if words.iter().any(inside) {
            return right(55);
        }
    }
    in_words(typed, words, [MISS, MISS, slip(30)])
}

/// Far more than any name takes to read. Many words with one first letter
/// have more ways to be typed than there is time for.
const TRIES: usize = 300;

/// `typed` as the starts of several words from `at` on, in order. How many
/// words it passes over.
fn starts(typed: &[char], words: &Words, at: usize, tries: &mut usize) -> Option<usize> {
    *tries = tries.checked_sub(1)?;
    let common = |word: &[char]| typed.iter().zip(word).take_while(|(a, b)| a == b).count();
    let most = common(words.word(at));
    (1..=most).rev().find_map(|taken| {
        let rest = &typed[taken..];
        if rest.is_empty() {
            return Some(0);
        }
        (at + 1..words.len())
            .find_map(|next| Some(starts(rest, words, next, tries)? + (next - at - 1)))
    })
}

/// One slip in four letters, two in eight: a letter wrong, missing, extra or
/// swapped with the next. The word may go on.
fn slipped(typed: &[char], word: &[char]) -> bool {
    const LONGEST: usize = 24;
    let allowed = match typed.len() {
        0..=3 => return false,
        4..=7 => 1,
        _ => 2,
    };
    if typed.len() > LONGEST || word.len() + allowed < typed.len() {
        return false;
    }
    // Hardly anyone misses the first letter, except by swapping it.
    if typed[0] != word[0]
        && !(typed[0] == word[1..].first().copied().unwrap_or(' ') && typed[1] == word[0])
    {
        return false;
    }
    let word = &word[..word.len().min(typed.len() + allowed)];
    let mut rows = [[0_usize; LONGEST + 3]; 3];
    for (i, cell) in rows[1][..=word.len()].iter_mut().enumerate() {
        *cell = i;
    }
    for i in 1..=typed.len() {
        rows[2][0] = i;
        for j in 1..=word.len() {
            let wrong = usize::from(typed[i - 1] != word[j - 1]);
            let mut cost = (rows[1][j - 1] + wrong)
                .min(rows[1][j] + 1)
                .min(rows[2][j - 1] + 1);
            if i > 1 && j > 1 && typed[i - 1] == word[j - 2] && typed[i - 2] == word[j - 1] {
                cost = cost.min(rows[0][j - 2] + 1);
            }
            rows[2][j] = cost;
        }
        rows.rotate_left(1);
    }
    rows[1][1..=word.len()].iter().any(|cost| *cost <= allowed)
}
