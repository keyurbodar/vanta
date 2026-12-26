use thiserror::Error;

const MAX_CAPTURES: usize = 32;

const MAX_DEPTH: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum PatternError {
    #[error("malformed pattern ({0})")]
    Malformed(&'static str),
    #[error("invalid capture index in pattern")]
    CaptureIndex,
    #[error("too many captures in pattern")]
    TooManyCaptures,
    #[error("pattern too complex")]
    TooComplex,
    #[error("pattern matching exceeded the instruction budget")]
    OutOfSteps,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Capture {
    Open { start: usize },
    Position { start: usize },
    Closed { start: usize, end: usize },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Match {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) captures: Vec<Capture>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Search {
    pub(crate) init: usize,

    pub(crate) last_end: Option<usize>,

    pub(crate) anchored: bool,

    pub(crate) plain: bool,
}

pub(crate) fn search(
    subject: &[u8],
    pattern: &[u8],
    options: Search,
    steps: &mut u64,
) -> Result<Option<Match>, PatternError> {
    let mut matcher = Matcher {
        subject,
        pattern,
        captures: Vec::new(),
        depth: 0,
        steps,
    };
    let mut start = options.init;
    while start <= subject.len() {
        matcher.captures.clear();
        let end = if options.plain {
            matcher.literal(start)?
        } else {
            matcher.run(start, 0)?
        };
        if let Some(end) = end
            && Some(end) != options.last_end
        {
            if matcher
                .captures
                .iter()
                .any(|c| matches!(c, Capture::Open { .. }))
            {
                return Err(PatternError::Malformed("unfinished capture"));
            }
            return Ok(Some(Match {
                start,
                end,
                captures: matcher.captures,
            }));
        }
        if options.anchored {
            break;
        }
        start += 1;
    }
    Ok(None)
}

struct Matcher<'a> {
    subject: &'a [u8],
    pattern: &'a [u8],
    captures: Vec<Capture>,
    depth: usize,
    steps: &'a mut u64,
}

type Step<T> = Result<T, PatternError>;

impl Matcher<'_> {
    fn spend(&mut self, steps: usize) -> Step<()> {
        match self.steps.checked_sub(steps as u64) {
            Some(left) => {
                *self.steps = left;
                Ok(())
            }
            None => {
                *self.steps = 0;
                Err(PatternError::OutOfSteps)
            }
        }
    }

    fn literal(&mut self, start: usize) -> Step<Option<usize>> {
        let candidate = self.subject[start..].iter().zip(self.pattern);
        let common = candidate.take_while(|(a, b)| a == b).count();
        self.spend(common + 1)?;
        Ok((common == self.pattern.len()).then_some(start + common))
    }

    fn run(&mut self, s: usize, p: usize) -> Step<Option<usize>> {
        if self.depth == MAX_DEPTH {
            return Err(PatternError::TooComplex);
        }
        self.depth += 1;
        let result = self.run_items(s, p);
        self.depth -= 1;
        result
    }

    fn run_items(&mut self, mut s: usize, mut p: usize) -> Step<Option<usize>> {
        loop {
            self.spend(1)?;
            let Some(&item) = self.pattern.get(p) else {
                return Ok(Some(s));
            };
            let following = self.pattern.get(p + 1).copied();
            match (item, following) {
                (b'(', Some(b')')) => {
                    return self.open_capture(s, p + 2, Capture::Position { start: s });
                }
                (b'(', _) => return self.open_capture(s, p + 1, Capture::Open { start: s }),
                (b')', _) => return self.close_capture(s, p + 1),
                (b'$', None) => return Ok((s == self.subject.len()).then_some(s)),
                (b'%', Some(b'b')) => {
                    let Some(next) = self.balance(s, p + 2)? else {
                        return Ok(None);
                    };
                    s = next;
                    p += 4;
                    continue;
                }
                (b'%', Some(b'f')) => {
                    p += 2;
                    if self.pattern.get(p) != Some(&b'[') {
                        return Err(PatternError::Malformed("missing '[' after '%f'"));
                    }
                    let end = self.item_end(p)?;
                    let previous = s.checked_sub(1).map_or(0, |i| self.subject[i]);
                    let current = self.subject.get(s).copied().unwrap_or(0);
                    if self.in_set(previous, p, end)? || !self.in_set(current, p, end)? {
                        return Ok(None);
                    }
                    p = end;
                    continue;
                }
                (b'%', Some(digit @ b'0'..=b'9')) => {
                    let Some(next) = self.back_reference(s, digit)? else {
                        return Ok(None);
                    };
                    s = next;
                    p += 2;
                    continue;
                }
                _ => {}
            }

            let end = self.item_end(p)?;
            match self.pattern.get(end) {
                Some(b'?') => {
                    if self.single(s, p, end)?
                        && let Some(matched) = self.run(s + 1, end + 1)?
                    {
                        return Ok(Some(matched));
                    }
                    p = end + 1;
                }
                Some(b'+') => {
                    return if self.single(s, p, end)? {
                        self.longest(s + 1, p, end)
                    } else {
                        Ok(None)
                    };
                }
                Some(b'*') => return self.longest(s, p, end),
                Some(b'-') => return self.shortest(s, p, end),
                _ => {
                    if !self.single(s, p, end)? {
                        return Ok(None);
                    }
                    s += 1;
                    p = end;
                }
            }
        }
    }

    fn item_end(&mut self, p: usize) -> Step<usize> {
        let mut at = p + 1;
        match self.pattern[p] {
            b'%' if at == self.pattern.len() => Err(PatternError::Malformed("ends with '%'")),
            b'%' => Ok(at + 1),
            b'[' => {
                const UNCLOSED: PatternError = PatternError::Malformed("missing ']'");
                if self.pattern.get(at) == Some(&b'^') {
                    at += 1;
                }

                loop {
                    let c = *self.pattern.get(at).ok_or(UNCLOSED)?;
                    at += if c == b'%' { 2 } else { 1 };
                    if *self.pattern.get(at).ok_or(UNCLOSED)? == b']' {
                        break;
                    }
                }
                self.spend(at - p)?;
                Ok(at + 1)
            }
            _ => Ok(at),
        }
    }

    fn single(&mut self, s: usize, p: usize, end: usize) -> Step<bool> {
        self.spend(1)?;
        let Some(&c) = self.subject.get(s) else {
            return Ok(false);
        };
        Ok(match self.pattern[p] {
            b'.' => true,
            b'%' => in_class(c, self.pattern[p + 1]),
            b'[' => self.in_set(c, p, end)?,
            literal => literal == c,
        })
    }

    fn in_set(&mut self, c: u8, p: usize, end: usize) -> Step<bool> {
        self.spend(end - p)?;
        let mut set = &self.pattern[p + 1..end - 1];
        let negated = set.first() == Some(&b'^');
        if negated {
            set = &set[1..];
        }
        let mut found = false;
        while !found {
            (found, set) = match set {
                [] => break,
                [b'%', class, rest @ ..] => (in_class(c, *class), rest),
                [low, b'-', high, rest @ ..] => ((*low..=*high).contains(&c), rest),
                [literal, rest @ ..] => (*literal == c, rest),
            };
        }
        Ok(found != negated)
    }

    fn longest(&mut self, s: usize, p: usize, end: usize) -> Step<Option<usize>> {
        let mut count = 0;
        while self.single(s + count, p, end)? {
            count += 1;
        }
        loop {
            if let Some(matched) = self.run(s + count, end + 1)? {
                return Ok(Some(matched));
            }
            if count == 0 {
                return Ok(None);
            }
            count -= 1;
        }
    }

    fn shortest(&mut self, mut s: usize, p: usize, end: usize) -> Step<Option<usize>> {
        loop {
            if let Some(matched) = self.run(s, end + 1)? {
                return Ok(Some(matched));
            }
            if !self.single(s, p, end)? {
                return Ok(None);
            }
            s += 1;
        }
    }

    fn open_capture(&mut self, s: usize, p: usize, capture: Capture) -> Step<Option<usize>> {
        if self.captures.len() == MAX_CAPTURES {
            return Err(PatternError::TooManyCaptures);
        }
        let level = self.captures.len();
        self.captures.push(capture);
        let matched = self.run(s, p)?;
        if matched.is_none() {
            self.captures.truncate(level);
        }
        Ok(matched)
    }

    fn close_capture(&mut self, s: usize, p: usize) -> Step<Option<usize>> {
        let open = self.captures.iter().enumerate().rev();
        let (level, start) = open
            .filter_map(|(level, capture)| match capture {
                Capture::Open { start } => Some((level, *start)),
                _ => None,
            })
            .next()
            .ok_or(PatternError::Malformed("invalid pattern capture"))?;
        self.captures[level] = Capture::Closed { start, end: s };
        let matched = self.run(s, p)?;
        if matched.is_none() {
            self.captures[level] = Capture::Open { start };
        }
        Ok(matched)
    }

    fn balance(&mut self, s: usize, p: usize) -> Step<Option<usize>> {
        let (Some(&open), Some(&close)) = (self.pattern.get(p), self.pattern.get(p + 1)) else {
            return Err(PatternError::Malformed("missing arguments to '%b'"));
        };
        if self.subject.get(s) != Some(&open) {
            return Ok(None);
        }
        let mut nesting = 1_usize;
        for at in s + 1..self.subject.len() {
            self.spend(1)?;
            let c = self.subject[at];
            if c == close {
                nesting -= 1;
                if nesting == 0 {
                    return Ok(Some(at + 1));
                }
            } else if c == open {
                nesting += 1;
            }
        }
        Ok(None)
    }

    fn back_reference(&mut self, s: usize, digit: u8) -> Step<Option<usize>> {
        let index = usize::from(digit - b'0').checked_sub(1);
        let (start, end) = match index.and_then(|i| self.captures.get(i)) {
            Some(Capture::Closed { start, end }) => (*start, *end),

            Some(Capture::Position { .. }) => return Ok(None),
            _ => return Err(PatternError::CaptureIndex),
        };
        self.spend(end - start)?;
        let found = self.subject[s..].starts_with(&self.subject[start..end]);
        Ok(found.then_some(s + end - start))
    }
}

fn in_class(c: u8, class: u8) -> bool {
    let found = match class.to_ascii_lowercase() {
        b'a' => c.is_ascii_alphabetic(),
        b'c' => c.is_ascii_control(),
        b'd' => c.is_ascii_digit(),
        b'g' => c.is_ascii_graphic(),
        b'l' => c.is_ascii_lowercase(),
        b'p' => c.is_ascii_punctuation(),

        b's' => c.is_ascii_whitespace() || c == 0x0b,
        b'u' => c.is_ascii_uppercase(),
        b'w' => c.is_ascii_alphanumeric(),
        b'x' => c.is_ascii_hexdigit(),
        _ => return class == c,
    };
    found != class.is_ascii_uppercase()
}
