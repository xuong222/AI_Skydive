//! The command lines the brain sends in `computer.commands` (canonical form,
//! the same grammar as the Python and Swift parsers):
//!
//! ```text
//! move X Y            click X Y [left|right|middle] [xN]    double X Y
//! drag X1 Y1 X2 Y2    scroll X Y DX DY                       type "text"
//! press KEY[+KEY]     hold KEY | release KEY                 wait MS
//! press #N            type #N "text"                         focus #N
//! open "Name"         wait MS
//! circle/arrow/highlight/clear/point X Y   (ink: drawn, never posted)
//! inspect/say/done/note/task/point "..."   (no input: acknowledged as noop)
//! ```

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Line {
    Move { x: i64, y: i64 },
    Click { x: i64, y: i64, button: Button, count: u32 },
    Double { x: i64, y: i64 },
    Drag { x1: i64, y1: i64, x2: i64, y2: i64 },
    Scroll { x: i64, y: i64, dx: i64, dy: i64 },
    Type { text: String },
    Press { keys: Vec<String> },
    Hold { key: String },
    Release { key: String },
    Wait { ms: u64 },
    /// Launch an app or folder, or bring the bound app forward.
    Open { name: String },
    /// Guide ink. `point` with coordinates, `circle`, `arrow`, `highlight`, `clear`.
    /// `element` carries one element id in `nums` and is resolved by the session.
    Ink { shape: String, nums: Vec<i64>, label: Option<String> },
    PressElement { n: u32 },
    TypeElement { n: u32, text: String },
    FocusElement { n: u32 },
    /// say, done, note, task, inspect, point "instruction": nothing is posted.
    NoInput { verb: String },
}

pub const MAX_TYPE_CHARS: usize = 2_000;
pub const MAX_WAIT_MS: u64 = 10_000;

impl Line {
    pub fn is_element(&self) -> bool {
        matches!(self, Line::PressElement { .. } | Line::TypeElement { .. } | Line::FocusElement { .. })
    }
    /// The frame-pixel point a pointer line acts on (first point for drag).
    pub fn point(&self) -> Option<(i64, i64)> {
        match *self {
            Line::Move { x, y } | Line::Click { x, y, .. } | Line::Double { x, y } | Line::Scroll { x, y, .. } => {
                Some((x, y))
            }
            Line::Drag { x1, y1, .. } => Some((x1, y1)),
            _ => None,
        }
    }
    pub fn posts_input(&self) -> bool {
        !matches!(self, Line::NoInput { .. } | Line::Wait { .. } | Line::Ink { .. })
    }
}

fn int(tok: Option<&str>) -> Result<i64, String> {
    tok.ok_or("missing number")?.parse::<i64>().map_err(|_| "not a number".to_string())
}

fn element_id(tok: &str) -> Option<Result<u32, String>> {
    let digits = tok.strip_prefix('#')?;
    Some(match digits.parse::<u32>() {
        Ok(n) if (1..=100_000).contains(&n) => Ok(n),
        _ => Err("bad element id".into()),
    })
}

/// Parse one double-quoted string with `\\ \" \n \t` escapes. Returns (text, rest).
pub fn unquote(s: &str) -> Result<(String, &str), String> {
    let s = s.trim_start();
    let mut chars = s.char_indices();
    if !matches!(chars.next(), Some((_, '"'))) {
        return Err("expected a quoted string".into());
    }
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Ok((out, &s[i + 1..])),
            '\\' => match chars.next() {
                Some((_, 'n')) => out.push('\n'),
                Some((_, 't')) => out.push('\t'),
                Some((_, c @ ('"' | '\\'))) => out.push(c),
                _ => return Err("bad escape".into()),
            },
            c => out.push(c),
        }
    }
    Err("unterminated string".into())
}

pub fn parse(line: &str) -> Result<Line, String> {
    let line = line.trim();
    let (verb, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let rest = rest.trim();
    let mut toks = rest.split_whitespace();
    let parsed = match verb {
        "move" => Line::Move { x: int(toks.next())?, y: int(toks.next())? },
        "click" => {
            if let Some(n) = toks.clone().next().and_then(element_id) {
                let n = n?;
                toks.next();
                if toks.next().is_some() {
                    return Err("too many arguments".into());
                }
                return Ok(Line::PressElement { n });
            }
            let (x, y) = (int(toks.next())?, int(toks.next())?);
            let mut button = Button::Left;
            let mut count = 1;
            for t in toks.by_ref() {
                match t {
                    "left" => button = Button::Left,
                    "right" => button = Button::Right,
                    "middle" => button = Button::Middle,
                    t if t.starts_with('x') => {
                        count = t[1..].parse::<u32>().map_err(|_| "bad click count")?;
                        if !(1..=3).contains(&count) {
                            return Err("click count must be 1 to 3".into());
                        }
                    }
                    _ => return Err(format!("unknown click option {t}")),
                }
            }
            Line::Click { x, y, button, count }
        }
        "double" => Line::Double { x: int(toks.next())?, y: int(toks.next())? },
        "drag" => Line::Drag { x1: int(toks.next())?, y1: int(toks.next())?, x2: int(toks.next())?, y2: int(toks.next())? },
        "scroll" => Line::Scroll { x: int(toks.next())?, y: int(toks.next())?, dx: int(toks.next())?, dy: int(toks.next())? },
        "type" => {
            if let Some(first) = rest.split_whitespace().next()
                && let Some(n) = element_id(first)
            {
                let (text, tail) = unquote(&rest[first.len()..])?;
                if !tail.trim().is_empty() {
                    return Err("text after the closing quote".into());
                }
                return check_len(Line::TypeElement { n: n?, text });
            }
            let (text, tail) = unquote(rest)?;
            if !tail.trim().is_empty() {
                return Err("text after the closing quote".into());
            }
            return check_len(Line::Type { text });
        }
        "press" => {
            // `press ctrl + c` is the same combo as `press ctrl+c`. Python drops
            // those spaces before splitting on '+'.
            if rest.contains('+') {
                let combo: String = rest.chars().filter(|c| !c.is_whitespace()).collect();
                return Ok(Line::Press { keys: combo_keys(&combo)? });
            }
            let combo = toks.next().ok_or("missing key")?;
            if let Some(n) = element_id(combo) {
                if toks.next().is_some() {
                    return Err("too many arguments".into());
                }
                return Ok(Line::PressElement { n: n? });
            }
            Line::Press { keys: combo_keys(combo)? }
        }
        "focus" => match toks.next().and_then(element_id) {
            Some(n) => Line::FocusElement { n: n? },
            None => return Err("focus needs #N".into()),
        },
        "hold" | "release" => return parse_hold_release(verb, rest),
        "wait" => {
            let ms = int(toks.next())?;
            if !(0..=MAX_WAIT_MS as i64).contains(&ms) {
                return Err("wait out of range".into());
            }
            if toks.next().is_some() {
                return Err("too many arguments".into());
            }
            return Ok(Line::Wait { ms: ms as u64 });
        }
        "open" => return parse_open(rest),
        "point" => return parse_point(rest),
        "circle" => return parse_ink("circle", rest, 3),
        "arrow" => return parse_ink("arrow", rest, 4),
        "highlight" => return parse_ink("highlight", rest, 4),
        "clear" => {
            if rest.is_empty() {
                return Ok(Line::Ink { shape: "clear".into(), nums: vec![], label: None });
            }
            return Err("too many arguments".into());
        }
        "inspect" | "say" | "done" | "note" | "task" => return Ok(Line::NoInput { verb: verb.into() }),
        "" => return Err("empty line".into()),
        other => return Err(format!("unknown verb {other}")),
    };
    if toks.next().is_some() {
        return Err("too many arguments".into());
    }
    Ok(parsed)
}

/// Alt+F4 closes the window in front. The grammar calls Alt `option`; a model
/// also writes `alt`. It is not a system shortcut such as Alt+Tab.
pub fn alt_f4(keys: &[String]) -> bool {
    if keys.len() != 2 {
        return false;
    }
    let mut alt = false;
    let mut f4 = false;
    for key in keys {
        match key.as_str() {
            "option" | "alt" | "rightoption" | "rightalt" => alt = true,
            "f4" => f4 = true,
            _ => return false,
        }
    }
    alt && f4
}

fn combo_keys(combo: &str) -> Result<Vec<String>, String> {
    let keys: Vec<String> = combo.split('+').map(|k| k.to_ascii_lowercase()).collect();
    if keys.iter().any(String::is_empty) {
        return Err("empty key in combo".into());
    }
    Ok(keys)
}

/// `hold mouse [left|right|middle]` and `release mouse` press a button.
/// `release all` lets the held keys and buttons go. The left button is stored
/// as `mouse`; the others keep the button in the key (`mouse:right`).
fn parse_hold_release(verb: &str, rest: &str) -> Result<Line, String> {
    let mut toks = rest.split_whitespace();
    let first = toks.next().ok_or("missing key")?.to_ascii_lowercase();
    let key = if first == "mouse" {
        let button = match toks.next() {
            None => "mouse".to_string(),
            Some(name) => match name.to_ascii_lowercase().as_str() {
                "left" => "mouse".to_string(),
                "right" => "mouse:right".to_string(),
                "middle" => "mouse:middle".to_string(),
                other => return Err(format!("unknown mouse button {other}")),
            },
        };
        button
    } else if verb == "release" && first == "all" {
        "all".to_string()
    } else {
        first
    };
    if toks.next().is_some() {
        return Err("too many arguments".into());
    }
    Ok(if verb == "hold" { Line::Hold { key } } else { Line::Release { key } })
}

fn parse_open(rest: &str) -> Result<Line, String> {
    let (name, tail) = unquote(rest)?;
    if !tail.trim().is_empty() {
        return Err("text after the closing quote".into());
    }
    if name.trim().is_empty() {
        return Err("open needs a name".into());
    }
    Ok(Line::Open { name })
}

fn parse_ink(shape: &str, rest: &str, n: usize) -> Result<Line, String> {
    let (nums, left) = take_ints(rest, n)?;
    if !left.is_empty() {
        return Err("too many arguments".into());
    }
    Ok(Line::Ink { shape: shape.into(), nums, label: None })
}

fn parse_point(rest: &str) -> Result<Line, String> {
    if rest.is_empty() {
        return Err("point needs a target".into());
    }
    if rest.starts_with('"') {
        let (_text, tail) = unquote(rest)?;
        if !tail.trim().is_empty() {
            return Err("text after the closing quote".into());
        }
        return Ok(Line::NoInput { verb: "point".into() });
    }
    if rest.starts_with('#') {
        let (id, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let n = element_id(id).ok_or("bad element id")??;
        let label = optional_label(after)?;
        return Ok(Line::Ink { shape: "element".into(), nums: vec![i64::from(n)], label });
    }
    let (nums, left) = take_ints(rest, 2)?;
    let label = optional_label(left)?;
    Ok(Line::Ink { shape: "point".into(), nums, label })
}

fn take_ints(rest: &str, n: usize) -> Result<(Vec<i64>, &str), String> {
    let mut left = rest.trim_start();
    let mut nums = Vec::with_capacity(n);
    for _ in 0..n {
        if left.is_empty() {
            return Err("missing number".into());
        }
        let (tok, next) = left.split_once(char::is_whitespace).unwrap_or((left, ""));
        nums.push(int(Some(tok))?);
        left = next.trim_start();
    }
    Ok((nums, left))
}

fn optional_label(rest: &str) -> Result<Option<String>, String> {
    let rest = rest.trim();
    if rest.is_empty() {
        return Ok(None);
    }
    let (text, tail) = unquote(rest)?;
    if !tail.trim().is_empty() {
        return Err("text after the closing quote".into());
    }
    Ok(Some(text))
}

fn check_len(line: Line) -> Result<Line, String> {
    match &line {
        Line::Type { text } | Line::TypeElement { text, .. } if text.chars().count() > MAX_TYPE_CHARS => {
            Err("text too long".into())
        }
        _ => Ok(line),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_demo_script_and_elements() {
        assert_eq!(parse("move 640 360").unwrap(), Line::Move { x: 640, y: 360 });
        assert_eq!(
            parse("click 640 360 right x2").unwrap(),
            Line::Click { x: 640, y: 360, button: Button::Right, count: 2 }
        );
        assert_eq!(parse(r#"type "hello \"you\"\n""#).unwrap(), Line::Type { text: "hello \"you\"\n".into() });
        assert_eq!(parse("press cmd+Space").unwrap(), Line::Press { keys: vec!["cmd".into(), "space".into()] });
        assert_eq!(parse("press ctrl + c").unwrap(), Line::Press { keys: vec!["ctrl".into(), "c".into()] });
        assert_eq!(parse("hold mouse").unwrap(), Line::Hold { key: "mouse".into() });
        assert_eq!(parse("hold mouse right").unwrap(), Line::Hold { key: "mouse:right".into() });
        assert_eq!(parse("release mouse").unwrap(), Line::Release { key: "mouse".into() });
        assert_eq!(parse("release all").unwrap(), Line::Release { key: "all".into() });
        assert_eq!(parse("press #3").unwrap(), Line::PressElement { n: 3 });
        assert_eq!(parse("click #3").unwrap(), Line::PressElement { n: 3 });
        assert_eq!(parse(r#"type #2 "Jev""#).unwrap(), Line::TypeElement { n: 2, text: "Jev".into() });
        assert_eq!(parse("focus #9").unwrap(), Line::FocusElement { n: 9 });
        assert_eq!(parse(r#"say "This is a dry run.""#).unwrap(), Line::NoInput { verb: "say".into() });
        assert_eq!(parse("drag 1 2 3 4").unwrap().point(), Some((1, 2)));
        assert_eq!(parse(r#"open "Notepad""#).unwrap(), Line::Open { name: "Notepad".into() });
        assert_eq!(parse("wait 20").unwrap(), Line::Wait { ms: 20 });
        assert_eq!(
            parse("circle 1 2 3").unwrap(),
            Line::Ink { shape: "circle".into(), nums: vec![1, 2, 3], label: None }
        );
        assert_eq!(
            parse(r#"point 4 5 "here""#).unwrap(),
            Line::Ink { shape: "point".into(), nums: vec![4, 5], label: Some("here".into()) }
        );
        assert_eq!(parse(r#"point "Click the button""#).unwrap(), Line::NoInput { verb: "point".into() });
        assert_eq!(
            parse(r#"point #2 "Search""#).unwrap(),
            Line::Ink { shape: "element".into(), nums: vec![2], label: Some("Search".into()) }
        );
        assert!(!parse("circle 1 2 3").unwrap().posts_input());
        assert!(parse(r#"open "Notepad""#).unwrap().posts_input());
    }

    #[test]
    fn rejects_malformed_lines() {
        for bad in ["", "click", "click 1", "click 1 2 sideways", "click 1 2 x9", "type hello", r#"type "a" b"#,
                    "press", "press a++b", "focus 3", "press #0", "press #3 extra", "click #3 extra",
                    "hold mouse sideways", "wait 99999", "rm -rf /", "move 1 2 3"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let long = format!("type \"{}\"", "a".repeat(MAX_TYPE_CHARS + 1));
        assert!(parse(&long).is_err());
    }
}
